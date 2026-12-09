# xdis: implementation plan

xdis is a distributed, fault-tolerant batch runner written in Rust. v1 converts comic archives (CBZ/ZIP) to AVIF
across two machines. It is also built to run other batch jobs, starting with per-file ffmpeg. It replaces the
single-host tool [`czbtoavif.rs`](czbtoavif.rs) and must keep that tool's output rules (see E2).

**Renamed from xdo (2026-12-08).** The project, crates, binary (`xdis`; `xd` keeps its name) and
environment variables (`XDIS_*`) were renamed; the folder is still `~/Projects/xdo`. State from before the
rename keeps working, so runs started as xdo resume:
- A tree with a `.xdo` directory and no `.xdis` keeps using `.xdo`. Its lock is the same file, so an old build
  and a new one never run on one tree at once. Scans skip both names.
- The ledger is `~/.local/state/xdis/xdis.db`, or `~/.local/state/xdo/xdo.db` when only that exists; the run
  logs sit beside it. The config is `~/.config/xdis/xdis.toml`, or `~/.config/xdo/xdo.toml` likewise.
- Each `XDO_*` variable is read as `XDIS_*` unless that is set too (`xdis::legacy_env`).
- New default scratch on ssh workers is `~/.cache/xdis`; old `~/.cache/xdo` folders can be removed by hand.
- `XDO-nn` story IDs and `plan-xdo.md` belong to xs-rs (`../xsyncv4`) and keep their names.

This plan is written so that an agent with no prior context can implement it. Read **Context**, **Decisions** and
**Architecture** before starting any epic. Every story has acceptance criteria. A story is done only when they pass.

---

## 1. Context

### Machines

| | Coordinator host (this box) | `apollo`, 192.168.1.115 |
|---|---|---|
| CPU | Ryzen 9 7950X, 16C/32T, Zen 4 | Ryzen 9 7900X, 12C/24T, Zen 4 |
| RAM | 61 GB | 30 GB |
| OS | CachyOS, with packages from `cachyos-extra-znver4` | Arch Linux |
| Storage | ZFS pool `tank` mounted at `/mnt/raid6` (zstd, recordsize 1M) | Local disk; `/tmp` is a 16 GB tmpfs |
| Network | `enp18s0`, **1 GbE** | 10 GbE NIC, limited by the coordinator's 1 GbE |
| Tools | avifenc, avifdec, magick, cargo | ffmpeg, python3, cargo. **No avifenc/avifdec/magick yet** (install with pacman, E0) |
| Access | n/a | Passwordless SSH from the coordinator worked until 2026-12-08, when ssh to port 22 began timing out |

**Test remote until apollo is back: `mac`, 192.168.2.1.** An M1 Max MacBook Pro: macOS 26.6.2, arm64, 10 cores,
64 GB. Passwordless ssh works. It has cargo, brew and ffmpeg; avifenc, avifdec, magick, fd and xs-rs still need
installing (`docs/hosts.md`). Use it for every manual two-host test. It is also the first non-Linux worker, so the
worker must build and run on macOS (`flock`, `statvfs` and process groups all exist there), and the mismatch check
(E8) will flag its Homebrew encoder builds, which makes it a good test of that check.

### The data

- The first target is `/mnt/raid6/comics/Dekai Manga Archive [Fall 2020]/`. It holds thousands of CBZ files in
  about 3,400 directories. Single archives can exceed 1,200 pages.
- `czbtoavif` is converting this tree in place right now. Books it has finished contain only `.avif` pages. xdis
  must treat those books as done without any record of the earlier run (story E2.1).
- Never run xdis against a tree while `czbtoavif` is also converting it (story E1.4 guards against this).

### Existing code

- [`czbtoavif.rs`](czbtoavif.rs) is the single-host tool. It is the **behavioral reference** for the comics job:
  member safety, naming, encoder arguments, verification, packing and publication. Keep the file in the repo for
  reference. Do not build it as part of the workspace.
- **xs-rs** is the Rust rsync work-alike in `../xsyncv4/rs/`: the maintained implementation, with the integration
  line on `main`. xdis runs it as a subprocess for every byte that crosses the network, using the rsync-style CLI
  with `--files-from`, `--progress=json` and `--no-fallback`. The deprecated C++ `xs` in `../xsyncv4/src/` and its
  `--app` protocol are **not** used. `~/Projects/xsyncv4-rs*` are stale copies; ignore them. The changes xdis needs
  from xs-rs are planned in `../xsyncv4/plan-xdo.md` (stories `XDO-nn`).

## 2. Decisions already made

These were settled with the owner. Do not reopen them in v1.

1. **Language:** Rust (2021 edition, stable toolchain), in a Cargo workspace.
2. **Topology:** one coordinator on the storage host. It is the only process that reads or writes the library.
   Workers run on the coordinator host and on `apollo`. Each worker only reads and writes its own scratch
   directory.
3. **Transport:** data moves through xs-rs over ssh, one `xs-rs` process per batch of files. All transfers start
   on the coordinator, which pushes inputs and pulls results. The local worker reads and writes coordinator staging
   directly and does not use xs-rs. A library and session form of xs-rs (XDO-06) may replace the subprocess later,
   behind the same `Transport` trait.
4. **Control plane:** the coordinator starts each remote worker as `ssh <host> <xdis-path> worker --stdio` and
   speaks NDJSON over that channel. The local worker is the same binary, started as a child process with
   pipes. There are no listening sockets, no HTTP and no shared filesystem.
5. **Unit of work for comics:** a task is a **chunk of pages** (default 12) from one archive, not a whole
   archive. Pages from one large archive spread across both machines.
6. **State:** a SQLite ledger (WAL mode) on the coordinator holds all state. A coordinator restart resumes from it.
   Every finished chunk is kept on disk, so a restart never re-encodes it.
7. **Tools on apollo:** install with `pacman` (`libavif`, `imagemagick`). Differences in tool versions or builds
   between hosts are expected, and E8 handles them.
8. **Version mismatches:** the coordinator detects differences between workers and **asks the operator to confirm**
   before using a worker that differs (E8).
9. **Ctrl-C:** the first press drains, the second aborts, and every state leaves a run that can resume (E7).
10. **One job per run in v1.** Queuing several jobs is a v2 topic and is still open for discussion (§9).
11. **ffmpeg:** per-file jobs in v1 (E9). Chunked (scene-split) encoding is written up for v2 (§8).
12. **`xd`:** an `fd -x` work-alike that spreads the commands across both machines (E13). `fd` does the
    searching, on the coordinator.

## 3. Glossary

| Term | Meaning |
|---|---|
| **Run** | One invocation's identity: job kind, canonical input root, output root or in-place, and job options. A rerun with the same identity resumes the same run. |
| **Unit** | The thing that is published: one archive (comics) or one media file (ffmpeg). |
| **Task** | A piece of a unit that a worker executes: a chunk of pages, or a whole file for per-file jobs. |
| **Session** | One live connection between the coordinator and one worker process. It ends when the channel closes. |
| **Slot** | One concurrent task on a worker. Each task runs its tools single-threaded (`avifenc --jobs 1`). |
| **Fingerprint** | A worker's reported identity: xdis build, tool versions, environment, and the calibration output hash (E8). |
| **Staging** | The coordinator's private directory for extracted pages, received results and packed archives. |
| **Scratch** | A worker's private directory for task inputs and outputs. |

## 4. Architecture

```
coordinator host                                                     apollo
┌─────────────────────────────────────────────────────────────┐      ┌──────────────────────────┐
│ xdis run …                                                    │      │ xdis worker --stdio       │
│  ├─ scanner ─► ledger (SQLite) ◄─ scheduler ─► display       │ ssh  │  ├─ slots × 24           │
│  ├─ planner: extract pages into staging task directories     │◄────►│  │   avifenc / avifdec    │
│  ├─ transport: local | xs-rs (push in/, pull out/) ──────────┼xs-rs►│  └─ scratch:             │
│  ├─ finalizer: pack, verify, commit (atomic rename)          │      │     ~/.cache/xdis/<run>/  │
│  └─ local worker (child process, stdio) slots × 30           │      └──────────────────────────┘
└─────────────────────────────────────────────────────────────┘
```

### Workspace layout

```
xdis/
  Cargo.toml            workspace
  crates/
    xdis-proto/          control-plane message types (serde) and protocol version constant
    xdis-ledger/         SQLite schema, migrations, typed queries
    xdis-jobs/           the Job trait; comics_avif; command (per-file template)
    xdis-zip/            ZIP planning, extraction, packing and verification for comics (port of ZIP_HELPER)
    xdis-transport/      the Transport trait; LocalTransport; XsRsTransport (runs the xs-rs CLI)
    xdis/                binaries: `xdis` (CLI, coordinator, worker, scheduler, signals, display) and `xd` (E13)
  czbtoavif.rs          reference only, not a workspace member
  plan.md
```

Crates to use: `tokio` (rt-multi-thread, process, signal, io-util, sync, time), `rusqlite` (`bundled`), `serde`,
`serde_json`, `clap` (derive), `zip` (read, raw copy, write), `xxhash-rust` (`xxh3`), `tracing` and
`tracing-subscriber`, `thiserror`, `anyhow` (binary only), `nix` (`setsid`, `killpg`, `statvfs`), `toml`,
`tempfile` (tests). xs-rs is an external program, not a dependency: xdis finds it at the configured absolute path.

### The Job trait

```rust
pub trait Job: Send + Sync + 'static {
    /// Stable identifier, for example "comics-avif".
    fn kind(&self) -> &'static str;
    /// Tools the job needs on a worker, with the commands that report their versions (used by E8).
    fn requirements(&self) -> Requirements;
    /// Coordinator: list candidate units under the input root. Reads directories and metadata only.
    fn discover(&self, ctx: &RunCtx) -> Result<Vec<UnitCandidate>>;
    /// Coordinator: decide cheaply whether a unit is already done (comics: central-directory check).
    fn classify(&self, ctx: &RunCtx, unit: &UnitCandidate) -> Result<Classification>; // Todo | Done | Empty
    /// Coordinator: write task input directories into staging and return the task specs.
    fn plan(&self, ctx: &RunCtx, unit: &Unit, staging: &Path) -> Result<Vec<TaskSpec>>;
    /// Worker: run one task from input_dir into output_dir. Must write output_dir/manifest.json last.
    /// Must not touch anything outside output_dir, and must stop promptly when cancel fires.
    fn execute(&self, task: &TaskSpec, input_dir: &Path, output_dir: &Path, cancel: CancelToken)
        -> Result<TaskManifest, TaskError>;
    /// Coordinator: combine verified task outputs into a publication candidate (comics: pack and verify).
    fn finalize(&self, ctx: &RunCtx, unit: &Unit, results: &[TaskResult]) -> Result<Publication>;
}
```

The core (E6) performs the publication, which is the commit protocol. Jobs never rename into the library.

### Staging and scratch layout

```
<input-root>/.xdis/runs/<run-id>/            coordinator staging; the scanner always skips .xdis
  units/<unit-id>/tasks/<task-idx>/          task input: pages/<n>.<jpg|png> and task.json
  units/<unit-id>/incoming/<task-idx>/       pull destination; its contents are unverified
  units/<unit-id>/done/<task-idx>/           verified task outputs (renamed here from incoming/)
  errors.log
<book-dir>/.xdis-part-<run-id>-<unit-id>      the packed archive, in the source's own folder so rename is atomic
~/.cache/xdis/<run-id>/<session-id>/{in,out}  worker scratch (local worker: unused, it reads staging directly)
~/.local/state/xdis/xdis.db                    the ledger (XDG_STATE_HOME)
```

Writing the part file in the archive's own folder keeps the rename on one filesystem, even if a subfolder is a
separate ZFS dataset.

### Task lifecycle

```
pending → staged → pushing → queued@worker → running → pulling → verifying → done
   ▲                  │            │              │          │           │
   └──── requeue ─────┴────────────┴──────────────┴──────────┴───────────┘
      (transient error, lost session, cancel or drain-abort; attempts += 1 unless the cause was a lost worker)
running → failed(deterministic)   on the second deterministic failure, on two different workers when possible
```

Local tasks skip `pushing` and `pulling`. Unit states are: `pending → planning → encoding → finalizing →
committing → committed | skipped(empty | no-work | not-smaller) | failed`.

### Control protocol (NDJSON, one object per line, `"v":1`)

| Coordinator → worker | Worker → coordinator |
|---|---|
| `hello {proto, run_id, session_id, scratch_hint}` | `hello_ack {proto, xdis_version, git_rev, slots, scratch_root, fingerprint}` |
| `run_task {task_id, epoch, job, spec, input_dir, output_dir}` | `task_started {task_id, epoch}` |
| `cancel_task {task_id, epoch}` | `task_progress {task_id, epoch, done, total}` |
| `release {task_ids}`: delete scratch after a verified pull | `task_done {task_id, epoch, manifest}` |
| `drain {}`: accept no more tasks, finish the current ones | `task_failed {task_id, epoch, class, error}` with class `transient`, `deterministic` or `capability` |
| `abort {}`: cancel everything, clean up, exit | `heartbeat {busy, load1}` every 5 s |
| `ping {}` | `fingerprint_changed {fingerprint}` and `bye {reason}` |

The coordinator ignores a message whose `epoch` does not match the task's current lease. EOF on stdin means
`abort`. A worker never outlives its session.

---

## 5. Epics and user stories

The story format is: *As the operator, I want …, so that …*. The acceptance criteria (AC) are binding. The phrase
"the test" means an automated test in `cargo test` unless it says *manual*.

### E0: Workspace, prerequisites and conventions

- **E0.1: Workspace skeleton.** As the implementer, I want the Cargo workspace from §4 to build with
  `cargo build`, `cargo clippy -- -D warnings` and `cargo fmt --check`.
  *AC:* a CI script `scripts/check.sh` runs all three plus `cargo test`, and it passes on an empty skeleton.
- **E0.2: Prepare the remotes.** As the operator, I want each remote to have the encoders.
  *AC (manual, documented in `docs/hosts.md`):* on apollo, `sudo pacman -S --needed libavif imagemagick fd`. On the
  Mac test remote, `brew install libavif imagemagick fd`. On each, `avifenc --help` lists `--qcolor`, `--yuv` and
  `--depth`, and `avifdec --version` and `magick -version` work.
- **E0.3: xs-rs available.** As the operator, I want one pinned xs-rs build on both hosts.
  *AC:* depends on XDO-01 (`xs-rs --install apollo` from the pinned build). `xdis doctor` (E10.3) confirms that
  `xs-rs --version` reports the same commit locally and on apollo, and that a 1-file push and pull with
  `--no-fallback` succeed. The current `~/.local/bin/xs-rs` is a `rs/usb-progress` build; replace it with the pinned
  one.
- **E0.4: Config file.** As the operator, I want one TOML file that describes the workers.
  *AC:* `~/.config/xdis/xdis.toml` is parsed and validated, and errors name the field:
  ```toml
  [coordinator]
  xs_rs_path = "/home/sanjee/.local/bin/xs-rs"  # the pinned build (XDO-01)
  fd_path = "/usr/bin/fd"                       # used by xd (E13)

  [[worker]]
  name = "local"
  kind = "local"
  slots = 30            # default: nproc - 2

  [[worker]]
  name = "apollo"
  kind = "ssh"
  host = "192.168.1.115"  # or an ~/.ssh/config alias
  slots = 24            # default: the worker's nproc
  scratch = "~/.cache/xdis"
  xs_rs_path = "/home/sanjee/.local/bin/xs-rs"  # passed to xs-rs as --rsync-path
  ```

### E1: Run ledger, run identity and resume

- **E1.1: Schema and migrations.** As the implementer, I want the ledger to be the single source of truth.
  *AC:* migrations create these tables: `runs`, `units`, `tasks`, `attempts`, `sessions`, `approvals`,
  `commit_intents` and `classify_cache`. The DB is opened with `journal_mode=WAL` and `synchronous=FULL`.
  Every state transition is one transaction. Source identity is stored as **raw columns** (`size`, `mtime_ns`,
  `dev`, `ino`, `ctime_ns`), never as a hash, because Rust's `DefaultHasher` (which czbtoavif used) is not stable
  across compiler versions. A test kills the process during random transitions, reopens the DB, and finds it
  consistent.
- **E1.2: Run identity.** As the operator, I want rerunning the same command to resume, not restart.
  *AC:* the run identity is the job kind, the canonical input, the canonical output (or in-place) and a hash of the
  job options (xxh3 over canonical JSON). A matching run resumes. `--fresh` starts a new run and leaves
  committed units alone. `xdis runs` lists runs with their state and counts.
- **E1.3: Reconcile on start.** As the operator, I want a crashed or interrupted run to resume cleanly.
  *AC:* on start, every task in `pushing`, `queued`, `running`, `pulling` or `verifying` returns to `staged`.
  `incoming/*` directories are deleted. Every `done/<idx>` directory without a matching ledger row is checked
  against its `manifest.json` (sizes and xxh3). If it matches, it is adopted; otherwise it is deleted. Units in
  `committing` go through E6.3. A test seeds each state and checks the result.
- **E1.4: Exclusive run lock.** As the operator, I want protection against two runs on one tree.
  *AC:* xdis takes an `flock` on `<input-root>/.xdis/lock` for the whole run, and a second xdis fails with a clear
  message. If a `czbtoavif` process whose arguments (resolved against its working directory) overlap the input
  tree is running (`/proc` scan; a process whose arguments cannot be read counts), or a `.czbtoavif-work-*` directory changed in the
  last 10 minutes, xdis refuses to start unless `--ignore-czbtoavif` is given.

### E2: Comics job, `comics-avif`

Port the behavior of `czbtoavif.rs`. Where this section and the reference differ, this section wins.

- **E2.1: Discover and classify archives.** As the operator, I want finished archives skipped without reading
  their pages, including archives finished by `czbtoavif`.
  *AC:*
  - Walk the input recursively. Units are regular files ending `.cbz` or `.zip` (case-insensitive). Skip
    directories named `.xdis` and `.czbtoavif-work-*`. Count zero-byte files as `empty`.
  - Classify by reading **only the central directory**: if no entry is an eligible image (E2.2), the unit is
    `Done(no-work)`. If the only eligible images are PNGs, also check them for animation (E2.2) before deciding.
  - Cache classifications in `classify_cache` keyed by the raw stat columns, so a resumed scan of an unchanged
    tree opens no archives.
  - On a copy of 200 Dekai books, half of them already converted by czbtoavif, the converted half is classified
    `Done` and the rest `Todo`.
- **E2.2: Plan the archive.** As the operator, I want the same safety and naming rules as czbtoavif.
  *AC:* unit tests cover each rule:
  - Reject the archive (the unit fails) if any member name contains NUL or `\`, has an empty, `.` or `..` path
    component, starts with a drive letter (`^[A-Za-z]:`), or is a symlink (`external_attr >> 16` is `S_IFLNK`).
    Also reject it if two members collide after casefolding (use Unicode full casefold: the `caseless` crate, or
    `to_lowercase` as a documented approximation).
  - Eligible images are non-directory members whose suffix is `.jpg`, `.jpeg` or `.png`, case-insensitive.
  - A PNG is animated, and skipped, if an `acTL` chunk appears before `IDAT` or `IEND`. A bad signature or a
    truncated or invalid chunk header fails the archive. Chunk lengths are bounded by the member size.
  - Target name: replace the suffix with `.avif`. If that name collides (casefolded) with any source member
    or an earlier target, use `<original name>.avif`, then `<original name>.<n>.avif` for n = 2, 3, …
- **E2.3: Extract into chunks.** As the operator, I want each archive split into tasks of about 12 pages.
  *AC:* eligible pages, in member order, are grouped into chunks of `--chunk-pages` pages (default 12, range
  1–256). A chunk never spans two archives. Each chunk directory holds `pages/<n>.jpg` or `pages/<n>.png`, where
  `n` is the global page index, plus `task.json`. `task.json` lists, for each page, the member index, name,
  CRC32, uncompressed size and compressed size. Extraction streams with a bounded buffer and never loads a page
  fully into memory.
- **E2.4: Encode on the worker.** As the operator, I want byte-identical encoder behavior.
  *AC:*
  - Per page, run `avifenc --codec aom --qcolor 85 --qalpha 100 --yuv 444 --depth 10 --speed 6 --jobs 1 IN OUT`.
  - If it fails with stderr containing both `gray ICC profile` and `incompatible`, run
    `magick -limit thread 1 IN -profile <srgb.icc> -define png:color-type=6 <OUT>.srgb.png` and encode that file
    instead. The sRGB profile comes from `XDIS_SRGB_ICC` (accept `CZBTOAVIF_SRGB_ICC` as an alias) or the first
    path that exists in czbtoavif's list. If magick or the profile is missing, the task fails with class
    `capability`.
  - Verify with `avifdec --jobs 1 --info OUT`: stdout and stderr combined must contain `Bit Depth: 10` and
    `Format: YUV444`, matched as czbtoavif matches them (key trimmed of `*`, case-insensitive, first token of the
    value).
  - Write `manifest.json` last: for each page, the index, output name, size and xxh3-128.
  - Every child process runs in its own process group and is killed (`killpg`) on cancel.
  - On the same host with the same avifenc, the output AVIF bytes are identical to czbtoavif's for 50 sample
    pages.
- **E2.5: Pack and verify.** As the operator, I want a correct archive.
  *AC:*
  - Write `.xdis-part-<run>-<unit>` in the source's folder. Members appear in source order.
  - Image members are replaced by their AVIF under the target name, STORED, with the original
    `last_modified` time, comment, unix permissions and external attributes.
  - Directories are kept. Every other member is **raw-copied** with its original compression and CRC. This is a
    deliberate change from czbtoavif, which re-compressed them.
  - The archive comment is kept. ZIP64 is enabled when needed.
  - Before packing, the source's stat must be unchanged, and each planned member's name, CRC and size must match
    the plan.
  - After packing, reopen the part and check: the member count equals the source's, every CRC is read and
    verified, and every AVIF member's xxh3 matches the task manifest.
- **E2.6: Publication modes.** As the operator, I want in-place and output-directory modes, as before.
  *AC:*
  - `--in-place`: copy the source's permissions to the part, fsync it, recheck that the source is unchanged,
    rename it over the source, and fsync the directory.
  - `--output DIR`: the destination is `DIR/<relative path>` with a `.cbz` extension. Parent directories must be
    real directories, never symlinks. Publish with `link` + `unlink`, which never overwrites and works on Linux and macOS alike.
    If the destination exists, the unit is `skipped`.
  - Input and output must not contain each other. Two inputs that map to one destination are an error before any
    work starts.
  - `--smaller-only`, which is valid only with `--in-place`, keeps the original when the part is not smaller
    (`skipped(not-smaller)`).
  - An archive with no eligible pages is `skipped(no-work)`.
  - If any page fails, the unit fails, the original is kept, and every page error goes to `errors.log` with the
    page number and member name.

### E3: Worker

- **E3.1: Worker process.** As the operator, I want one worker binary that behaves the same locally and remotely.
  *AC:* `xdis worker --stdio` speaks §4's protocol. It reports its fingerprint (E8.1) in `hello_ack`, and runs at
  most `slots` tasks at once. Before accepting tasks it takes an `flock` on `<scratch>/<run-id>/worker.lock`, so
  only one worker per host serves a run. At start it deletes scratch from other sessions of the same run.
- **E3.2: The worker never outlives its session.** As the operator, I want no orphaned encoders on any host.
  *AC:* EOF on stdin, a broken pipe, `abort`, SIGTERM or SIGHUP each kill every task's process group, delete
  this session's scratch, and exit within 3 s. A test kills the coordinator with SIGKILL and finds no `avifenc`
  left on the worker host within 5 s, with apollo simulated by `ssh localhost`.
- **E3.3: Error classes.** As the operator, I want failures classified so retries are sensible.
  *AC:* a non-zero exit or verification failure on a page is `deterministic`. A missing tool or profile is
  `capability`. A worker-side I/O error (`ENOSPC`, `EIO`) and a kill by cancel are `transient`. Classes are part
  of `task_failed`.

### E4: Transport

- **E4.1: The Transport trait.** As the implementer, I want the scheduler to stay independent of how bytes move.
  *AC:* `Transport::push(batch) -> Vec<(task, Outcome)>` and `Transport::pull(batch) -> Vec<(task, Outcome)>`,
  where `Outcome` is `Success`, `Failed(e)`, `Cancelled` or `Unknown`. `LocalTransport` is a no-op that hands out
  the staging paths. `XsRsTransport` runs one xs-rs process per batch:
  ```sh
  xs-rs -a --no-fallback --rsync-path=<worker xs_rs_path> -e "ssh -F <private ssh config>" \
        --progress=json -0 --files-from=<list> <src-root>/ <dst-root>/
  ```
  - Push: `<staging-root>/` → `<host>:<scratch>/in/`. Pull: `<host>:<scratch>/out/` → `<staging-root>/incoming/`.
  - The NUL-separated list names **every file** individually, relative to the source root, and never a
    directory.
  - Read the JSON lines (`progress`, `file`, `complete`, plus `error` once XDO-02 lands) from **stderr**, where
    xs-rs writes them between its text messages (xsyncv4 `docs/json.md`); keep the other lines for the log.
  - Exit 0 means every listed file arrived. For exit 23 or 24, or an `error` record, check each task in the batch
    against its manifest, and mark only the incomplete tasks `Failed`. Exit 20 after xdis's own SIGTERM is
    `Cancelled`. Any other code, or a missing `complete` record, makes every task in the batch `Unknown`.
- **E4.2: Headless ssh with an owned control master.** As the operator, I want transfers to start fast and never
  prompt.
  *AC:*
  - For each ssh worker, the coordinator writes a private ssh config with `ControlMaster auto`, a private
    `ControlPath`, `ControlPersist 60`, `BatchMode yes`, `StrictHostKeyChecking yes` and `ServerAliveInterval 5`,
    then `Include ~/.ssh/config`. That config is used for the probe and deploy, xs-rs (`-e "ssh -F …"`) and the
    worker channel. *As built:* there is no separate `ssh -MNf`: the first connection becomes the master, a
    master that died is replaced by the next connection, and one left by a killed coordinator exits a minute
    after its last use.
  - On exit it stops the master (`ssh -O exit`).
  - If the link dies, the session is lost (E5.4), and transfers in flight are cancelled and their tasks requeued.
  - A test with an unknown host key fails within 1 s, without a prompt.
- **E4.3: Batching and prefetch.** As the operator, I want remote slots never to wait on the network.
  *AC:* each remote worker has a prefetch target of `ceil(slots × 1.5)` tasks either pushed or queued. Ready tasks
  for one worker are batched (up to 32, or whatever is ready within 200 ms) into one push. *As built:* a push
  takes whatever is ready at that moment, without waiting 200 ms. At most 2 pushes and
  2 pulls are in flight per worker. With the real 1 GbE link and a fake encoder that sleeps 2 s per page,
  apollo's slot utilization stays at or above 95% (measured from heartbeats).
- **E4.4: Verify before trusting.** As the operator, I want corrupted transfers caught.
  *AC:* after a pull, compare each file to the worker's manifest (size and xxh3-128). Use the `xxh3_128` in
  xs-rs's `file` records once XDO-05.1 lands; otherwise hash locally. On a match, `rename incoming/<idx>` to `done/<idx>` and
  send `release`. On a mismatch, mark the task `transient`, delete the incoming directory, and retry. `Unknown`
  outcomes are never treated as success.

### E5: Scheduler, leases and retries

- **E5.1: Open-unit window.** As the operator, I want archives to finish in order and staging to stay bounded.
  *AC:* archives are opened (planned and staged) while the encoders could use more work (about two tasks per
  slot; a unit still being planned counts as four), and never more than `--open-units` (default 16) at once.
  A fixed window of 4 starved 30 slots: four 50-page books in 12-page chunks make only about 20 tasks. Tasks are handed out earliest unit first,
  so the oldest open archive finishes first. A unit is planned only when its window slot frees. Staging bytes
  are tracked and shown.
- **E5.2: Leases.** As the operator, I want a lost worker's tasks to go back to the queue at once.
  *AC:* a lease is `(task, session, epoch)`. A session ends after 3 missed heartbeats (15 s), on channel EOF, or on
  a protocol error. Its tasks return to `staged` with a new epoch. Late messages carrying an old epoch are
  ignored. Each task also has a deadline of `pages × 120 s` (configurable). When it passes, the task is
  cancelled and requeued as `transient`.
- **E5.3: Retry policy.** As the operator, I want transient problems retried and broken inputs isolated.
  *AC:*
  - `transient`: up to 5 attempts with backoff of 2, 4, 8 and 16 s.
  - A lost session does not count as an attempt.
  - `deterministic`: retry once, preferring a different worker. A second deterministic failure fails the unit.
  - `capability`: route only to workers that have the capability. If none does, fail the unit with a message
    naming the missing tool.
  - Every attempt is recorded in `attempts`.
- **E5.4: Worker reconnection.** As the operator, I want apollo restored automatically after a reboot or network
  blip.
  *AC:* a dead SSH worker is restarted with backoff from 5 s to a 60 s cap. Each restart is a new session, and E8
  checks its fingerprint again. A test drops the link with `iptables` or by killing ssh, and the run completes.

### E6: Commit protocol and crash recovery

- **E6.1: Commit through an intent.** As the operator, I want every archive either fully replaced or untouched,
  even across crashes.
  *AC:* the commit sequence is:
  1. fsync the part.
  2. Insert a `commit_intents` row: the part path, size and xxh3, the source's stat columns, and the destination.
  3. Recheck the source.
  4. Rename.
  5. fsync the directory.
  6. Mark the unit `committed` and delete the intent, in one transaction.
- **E6.2: Clean staging after commit.** *AC:* after the commit, the unit's staging directory is deleted.
  Committed units keep their stats (bytes before and after) in the ledger.
- **E6.3: Recover an interrupted commit.** As the operator, I want a crash at any step of E6.1 resolved on restart.
  *AC:* for each remaining intent:
  - If the destination's size and xxh3 equal the part's, mark the unit committed and delete any leftover part.
  - Else, if the source matches the recorded stat, keep the part when it still verifies and repeat the commit
    from step 3; otherwise delete it and re-finalize.
  - Otherwise, fail the unit with "source changed during commit".
  A fault-injection test aborts after each step of E6.1 and checks every outcome.

### E7: Ctrl-C and clean exits

- **E7.1: Signal state machine.** As the operator, I want Ctrl-C to stop the run smoothly at any moment.
  *AC:*
  - **Running → Draining** on the first SIGINT, or on SIGTERM. Plan no new units, lease no new tasks, and send
    `drain` to every worker. Let tasks in flight finish, and pull, verify and commit any unit whose tasks all
    completed. Units that are partly encoded keep their `done/` chunks for the next run. The display shows
    "Draining: N tasks in flight (local a, apollo b). Press Ctrl-C again to abort."
  - **Draining → Aborting** on the second SIGINT. Send SIGTERM to every xs-rs process group (it exits 20 and removes its temporary files on both hosts, as XDO-04.1
    tests), send `abort` to every
    worker, kill local process groups, delete `incoming/*`, and return leased tasks to `staged`. This finishes
    within 5 s. Units in the middle of a commit finish the step they are in. A rename is never interrupted
    halfway, and E6 covers everything else.
  - **Third SIGINT:** exit immediately with code 130. The ledger is consistent at any instant (E1.1), and
    E1.3 cleans up on the next start.
  - Exit codes: `0` all done; `1` some units failed; `2` usage or config error; `3` a mismatch needs
    confirmation in non-interactive mode; `130` interrupted (resumable).
- **E7.2: Isolate children from the terminal.** As the operator, I want Ctrl-C to reach only the coordinator.
  *AC:* xs-rs processes, the local worker, the ssh processes and every `xd` command run in their own process groups (`setsid` or
  `process_group(0)`), so the terminal's SIGINT does not reach them. The coordinator alone decides how they stop.
- **E7.3: End-to-end interrupt test.** As the operator, I want proof that every interruption point can resume.
  *AC:* a test sends 1, 2 or 3 SIGINTs at random moments (500 trials with a fake encoder) and then reruns. Every
  final archive verifies, no archive is half-replaced, no orphan process or scratch directory remains, and
  the total number of encoded pages is at most the pages needed plus the chunks that were in flight.
- **E7.4: Drain with a deadline.** As the operator, I want a bounded drain under systemd.
  *AC:* `--drain-timeout 120s`. When it expires, Draining becomes Aborting.

### E8: Mismatch detection and confirmation

**Goal:** the coordinator notices when workers, or the same worker across sessions or runs, differ in ways that
could change output. It explains the difference and asks the operator before using that worker. This matters:
CachyOS ships `znver4`-tuned builds of libavif and libaom while apollo runs generic Arch builds, so identical
version strings can still produce different bytes.

- **E8.1: Worker fingerprint.** As the operator, I want each worker to report everything that affects output.
  *AC:* the fingerprint includes:
  - xdis's version, git revision and control protocol version.
  - OS name and version, and kernel.
  - CPU model.
  - For each required tool: its resolved path, the first line of its version output, and for avifenc the
    libavif version plus codec versions (aom) as `avifenc --version` reports them.
  - magick's version.
  - The sRGB profile's path and xxh3.
  - `xs-rs --version` on the worker host (ssh workers only; from XDO-05.2's `start` record once it lands).
  - **Calibration:** the worker runs the job's calibration set and reports the xxh3 of each output.

  The calibration set is built into the binary. For comics it is three tiny generated images: a color JPEG, an
  RGBA PNG, and a grayscale-ICC JPEG that triggers the fallback path. Calibration takes under 5 s. The
  fingerprint is canonical JSON, and its xxh3 is the fingerprint ID.
- **E8.2: Baseline and comparison.** As the operator, I want differences sorted by how much they matter.
  *AC:*
  - The **baseline** is the fingerprint accepted when the run first started, normally the local worker's. It is
    stored in `runs`.
  - Each session's fingerprint is compared with the baseline field by field:
    - **Blocking** (the worker cannot be used): a different protocol version, or a missing required tool.
    - **Confirm**: a different tool version, tool path, codec version, xdis git revision, xs-rs commit, profile
      hash, or **calibration output hash**.
    - **Info**: OS, kernel or CPU model alone.
  - Blocking and confirm differences go through E8.3. Info differences are logged only.
- **E8.3: Interactive confirmation.** As the operator, I want to see the difference and decide.
  *AC:* the coordinator prints a table of the differing fields, showing the baseline and the worker side by
  side, and asks:
  `[a] accept for this run   [e] exclude this worker for this run   [b] use this worker as the new baseline   [q] quit`.
  - While the prompt waits, other workers keep running. The worker in question gets no tasks.
  - The decision is stored in `approvals`, keyed by `(run, fingerprint ID)`, so a resume with an unchanged
    fingerprint does not ask again.
  - `b` re-baselines. Units that are already committed are not redone. Open units with chunks from the old
    baseline are listed, and the operator chooses whether to re-encode them or keep them as they are.
  - Choosing `b` or `a` with a calibration difference requires typing `yes`.
- **E8.4: Non-interactive mode.** As the operator, I want unattended runs to be safe.
  *AC:*
  - When stdin is not a TTY, a confirm-class difference excludes the worker and logs the fingerprint ID. If no
    worker is left, xdis exits with code 3.
  - `--accept-mismatch <fingerprint-id>` (repeatable) and `--exclude-worker <name>` pre-answer the prompt.
  - `xdis doctor` prints every worker's fingerprint ID and diff, so the operator can copy the ID.
- **E8.5: Changes during a run.** As the operator, I want an upgrade in the middle of a run (a `pacman -Syu` on
  apollo) noticed.
  *AC:*
  - Every 10 minutes, and on every reconnect, workers recompute the cheap part of the fingerprint (tool paths,
    `--version` output and file mtimes). They rerun calibration only if that part changed. A change sends
    `fingerprint_changed`.
  - The coordinator drains that worker. Its tasks in flight finish, but their results are held in `verifying`,
    not accepted, until the operator decides. Then it prompts as in E8.3.
  - A test swaps a fake avifenc's version mid-run and observes the drain and the prompt.
- **E8.6: Consistency within an archive.** As the operator, I want each archive's chunks to come from one
  accepted fingerprint group.
  *AC:*
  - Each task records the fingerprint ID that produced it.
  - At finalize, if an archive mixes fingerprint IDs that the operator accepted as "different output" (a
    calibration difference), finalizing pauses and asks once per run: `[k] keep mixed` or `[r] re-encode the
    minority chunks on the baseline`.
  - The choice is remembered. A test covers both answers.

### E9: Generic per-file command job (ffmpeg v1)

- **E9.1: Command template job.** As the operator, I want to run any one-file-in, one-file-out tool across
  both machines.
  *AC:* `xdis run command --job job.toml INPUT --output DIR` (or `--in-place`). The job file:
  ```toml
  kind = "command"
  match = ["*.mkv", "*.mp4"]                # globs, case-insensitive
  output_extension = "mkv"
  command = ["ffmpeg", "-hide_banner", "-nostdin", "-i", "{input}", "-c:v", "libsvtav1",
             "-preset", "6", "-crf", "30", "-c:a", "copy", "{output}"]
  verify = ["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "json", "{output}"]
  tools = ["ffmpeg", "ffprobe"]              # used for capability checks and the E8 fingerprint
  timeout_per_gb = "2h"
  ```
  - One task per file. The whole file is pushed and the output pulled through xs-rs.
  - This job and `xd` (E13) share one implementation, the `exec` job: E9 is its TOML form, and E13 is its fd-style
    command line.
  - The output is verified by `verify` (non-zero exit means failure), then committed through E6.
  - Template placeholders are only `{input}` and `{output}`, substituted as whole argv elements. There is no shell.
  - E8 calibration for command jobs runs each tool's version command only. There is no output calibration in v1.
- **E9.2: Large-file transport.** *AC:*
  - For a single file over 1 GB, push with xs-rs `-j 8`, and try `--direct` (measured; keep it only if faster on the
    1 GbE link).
  - Each worker keeps at most `slots` files in scratch.
  - Workers report free scratch space (`statvfs`) in every heartbeat. The coordinator waits, rather than fails,
    when a push would leave less than 10% free.

### E13: `xd`, a distributed `fd -x`

**Goal:** `xd <fd arguments> -x <command> -jN` behaves exactly like `fd <fd arguments> -x <command> -jN`, except
that the commands run on both machines. `fd` still finds the files, on the coordinator. xd sends each command
to a worker and brings back the files the command creates or changes.

Example: `xd -e mkv -x ffmpeg -i {} -c:v libsvtav1 -crf 30 {.}.av1.mkv -j4`.

Facts about `fd` 10.5.2 (installed on the coordinator) that xd must match. E13.8 checks them against the real
`fd`:
- `-x/--exec` runs the command once per result, in parallel. Everything after `-x` belongs to the command until
  a `\;` (or `;` as its own argument), after which fd arguments resume.
- Placeholders: `{}` path, `{/}` basename, `{//}` parent, `{.}` path without extension, `{/.}` basename without
  extension, `{{` and `}}` for literal braces. With no placeholder, `{}` is appended.
- Paths are printed relative to the current directory, with a `./` prefix when the search root is implicit
  (`./sub/b.txt`). `{.}` strips that prefix (`sub/b`) and `{//}` keeps it (`./sub`).
- Each command's stdout and stderr are buffered and printed together when it finishes, never interleaved with
  another command's. Completion order is not guaranteed.
- The exit status is 1 if any command fails, and 0 otherwise.
- `-j/--threads` defaults to the number of CPU cores (maximum 64) and sets both search and execution parallelism.
- `-X/--exec-batch` runs one command with all the results (`--batch-size` splits it).

Stories:

- **E13.1: Argument passthrough.** As the operator, I want every fd option to work unchanged.
  *AC:*
  - xd takes out only `-x/--exec` with its command, `-X/--exec-batch`, `-j/--threads`, and its own options. Its
    own options are all long and start with `--xd-`, so they cannot collide with fd's: `--xd-hosts`,
    `--xd-local-only`, `--xd-fresh`, `--xd-env`, `--xd-dry-run`.
  - Every other argument goes, in order, to `fd --print0 --color never …`, run on the coordinator in the current
    directory.
  - Without `-x` or `-X`, xd simply runs fd (`xd -e mkv` equals `fd -e mkv`).
  - xd uses the `fd` binary configured in `xdis.toml`, so search results are identical.
- **E13.2: Placeholders exactly like fd.** *AC:*
  - xd does the substitution itself, on the coordinator, using fd's rules above.
  - Each command is a plain argv; there is no shell, as with fd.
  - A table test compares xd's expansion with what the real fd passes to `printf '%s\0'` for 200 generated paths,
    including spaces, newlines, leading dashes, non-UTF-8 bytes, dotfiles, files without an extension, `a.tar.gz`,
    and absolute search roots.
- **E13.3: Local tasks are fd itself.** *AC:* a task assigned to the local worker runs in the real current
  directory with the real paths, exactly as fd would run it. Nothing is staged or copied.
- **E13.4: Remote tasks run in a mirror directory.** As the operator, I want a remote command to see the same
  relative paths and leave the same results.
  *AC:*
  - For a remote task, xd pushes the input file to `<scratch>/xd/<task>/root/<path as fd printed it>`. If the
    search root is absolute, it goes under `root/` plus the absolute path.
  - The worker runs the substituted argv with `<scratch>/xd/<task>/root` as its working directory, so `{}`,
    `{.}` and `{//}` mean the same relative paths there as locally. Absolute paths are rewritten to the mirror.
  - stdin is `/dev/null`.
  - The environment is the worker's own, plus any variables named with `--xd-env VAR` (repeatable), copied from
    the coordinator.
  - Before the command runs, the worker records every file in the mirror (path, size, mtime, inode).
    Afterwards it lists the **new** files and the **changed** files, by path, and hashes them (xxh3-128).
  - The coordinator pulls those files and publishes them at the matching real paths:
    - A new file is published only if nothing exists at that path (no-replace).
    - A changed input is replaced only if the source is unchanged since the push. This uses the E6 commit
      protocol.
    - Anything else is a conflict: the task fails, and the file stays in staging for inspection.
  - A file the command **deletes** is reported but not deleted locally in v1. The exception is
    `--xd-apply-deletes`, which removes the local file only when it is unchanged since the push.
  - Writes outside the mirror (absolute output paths, `/tmp`, network calls) are not captured. The help text and
    `--xd-dry-run` say so. `--xd-dry-run` lists the substituted commands and the host each would run on.
- **E13.5: Output and exit status like fd.** *AC:*
  - Each command's stdout and stderr are captured on the worker and sent with its result. The coordinator
    prints them in one block when the task completes: stdout to stdout, stderr to stderr, never interleaved with
    another task.
  - xd prints nothing else on stdout. Its progress line goes to stderr, only when stderr is a terminal.
  - The exit status is 1 if any command failed or any publication conflicted, 130 after an interrupt, and
    otherwise 0.
- **E13.6: `-jN` across two machines.** As the operator, I want `-jN` to mean what it means to fd, the total
  number of commands at once.
  *AC:*
  - The default N is the sum of all workers' slots.
  - When N is smaller, it is split across workers in proportion to their slots. The local worker is filled
    first, so a small N behaves like plain fd.
  - `--xd-hosts local=6,apollo=4` sets the split explicitly.
  - `--xd-local-only` turns xd into exactly fd.
  - The number of concurrent remote transfers counts separately from N.
- **E13.7: `-X` batches.** *AC:* `-X` runs on the coordinator only, through fd, unchanged, because one command
  needs all the files in one place. `--xd-batch-per-host` is a v2 idea.
- **E13.8: Ctrl-C, resume and mismatches.** *AC:*
  - xd runs as a run of the `exec` job, so it gets E7 behavior: one Ctrl-C drains (commands in flight finish and
    their outputs come back), two abort, three exit.
  - The run identity is the current directory, the fd arguments, the command template and the job file hash.
  - Rerunning the same xd after an **interrupted** run skips files whose command already succeeded and whose input
    is unchanged. It prints `resuming: 340 of 1,200 done` to stderr. `--xd-fresh` runs everything again.
  - A run that **completed** reruns everything, as fd would.
  - The command's program (argv[0]) is part of the E8 fingerprint: its resolved path on each host, plus
    `--version` output when the program accepts it. A difference between hosts prompts as in E8.3.
- **E13.9: Equivalence tests.** *AC:*
  - A test suite runs the same fd arguments and command templates through `fd -x` and through `xd -x` with a
    `localhost` ssh worker (E12.2). It compares the resulting directory trees (paths, sizes, contents), the
    multiset of output blocks, and the exit status.
  - Templates covered: `cp {} {.}.bak`, `sh -c 'tr a-z A-Z < {} > {.}.up'`, a command that fails for some
    files, a command that modifies `{}` in place, and one that creates a file in `{//}`.

### E10: Display, logs and the operator CLI

- **E10.1: Live display.** As the operator, I want to see progress per machine.
  *AC:* in-place ANSI redraw, as in czbtoavif's `draw`, with no alternate screen. Rows:
  - The totals bar.
  - Set bytes before and after, and the ratio.
  - A row per worker: busy and total slots, pages per minute, and push/pull rates.
  - A row per open unit: a page bar and its phase.
  - The run state (Running, Draining or Aborting).
  - Pending prompts.

  When stdout is not a TTY, print a summary line every 10 s. The display never blocks the scheduler, because it
  reads a snapshot.
- **E10.2: Logs.** *AC:* `errors.log` per run, with the unit, page and message. A `tracing` log goes to
  `~/.local/state/xdis/logs/<run>.log` at `info` (`-v` gives `debug`). Worker stderr is forwarded with a
  `[apollo]` prefix.
- **E10.3: Commands.** *AC:*
  - `xdis run …`: starts or resumes a run.
  - `xdis status [RUN]`: a snapshot from the ledger. It works while a run is active (read-only DB connection).
  - `xdis runs`: lists runs.
  - `xdis doctor [--worker NAME]`: tools, versions, fingerprints, diffs against the baseline, `xs-rs --version`
    on each host, and a 1-file push and pull.
  - `xdis clean RUN`: removes staging and scratch for a finished or abandoned run, after confirmation.

### E11: Deploying the worker binary

- **E11.1: Self-deploy.** As the operator, I want apollo to always run exactly the coordinator's xdis build.
  *AC:*
  - At session start the coordinator checks `<scratch>/bin/xdis-<git-rev>` on the worker. If it is missing, the
    coordinator pushes its own executable there with xs-rs, marks it executable, and runs it.
  - Linux workers get a `x86_64-unknown-linux-musl` build, so glibc differences cannot break it. Document the
    build command.
  - macOS workers (the Mac test remote) need an `aarch64-apple-darwin` build, and cross-compiling that from Linux
    needs Apple's SDK. So the coordinator pushes the source tree at its own git revision to the Mac, runs
    `cargo build --release` there (cargo is installed), and caches the result as `xdis-<git-rev>`.
  - An xdis version mismatch therefore cannot happen by accident. E8 still checks it.
  - *As built* (`crates/xdis/src/remote.rs`): the binary is `xdis-<version>-<first 12 hex of the executable's
    xxh3-128>`; a source build is `xdis-<version>-src<first 12 hex of the source tree's hash>`, built with the
    worker's `~/.cargo/bin/cargo` (or `cargo`) into a shared `<scratch>/src/target`. The source tree is
    `$XDIS_SOURCE_DIR`, or the tree this build came from if it still exists. `XDIS_DEPLOY=source` forces a source
    build. Build the coordinator with `cargo build --release --target x86_64-unknown-linux-musl`, so the copy
    it pushes to apollo is static.
  - The binary name collides with the Arch `xdis` package (an X11 window tool). Run it from the explicit path,
    never through `PATH`.

### E12: Test harness and acceptance

- **E12.1: Fake tools.** *AC:* setting `XDIS_TOOL_avifenc` (and likewise for each tool) to a path substitutes a
  stub. Stubs sleep, fail, crash, hang or emit gray-ICC errors as directed by the input filename. Tests use these
  stubs, never the real encoder, except in E12.3.
- **E12.2: Two-host simulation.** *AC:* integration tests use an SSH worker at `localhost` with a separate scratch
  root, so the full xs-rs path is exercised in CI (sshd plus the pinned xs-rs required). Manual two-host runs use
  the Mac test remote (`mac` in `docs/xdis.example.toml`). Fault injection covers:
  killing the worker, killing ssh, killing xs-rs mid-push and mid-pull, filling the disk (a small tmpfs), corrupting a
  pulled file, changing the source mid-run, and changing the fingerprint mid-run.
- **E12.3: Real acceptance (manual, before the full library).** *AC:*
  - Copy 50 unconverted Dekai archives, including the largest available, to a scratch dataset. Run
    `xdis run comics-avif --in-place` with both workers.
  - Every archive verifies, and its member names and order match the source with the E2.2 renames.
  - Both machines show utilization at or above 90% while open units have pending tasks.
  - Then: Ctrl-C once (drain), resume, Ctrl-C twice (abort), resume, unplug apollo's cable for 60 s, resume.
    The final result is identical to an uninterrupted run (same AVIF bytes per page per fingerprint group).
  - Record the throughput against czbtoavif on the same set.

---

## 6. Implementation order

**Status (2026-12-08):** the full Dekai run (step 10) has started. Steps 1–8 are implemented (E9.2 without `--direct` and its measurements), except for the manual host setup (E0.2, E0.3), which
waits on the installs in `docs/hosts.md` and a pinned xs-rs (XDO-01), and the parts of step 5 that need a
second host (listed in the step 5 notes). `scripts/check.sh` passes.

Step 2 notes, for whoever continues:
- `xdis run comics-avif` converts on this machine: `crates/xdis/src/comics.rs` (driver), `crates/xdis-zip` (plan,
  extract, pack, verify), `crates/xdis-jobs` (`comics::execute_chunk`, cancellable process groups), and the
  ledger's `units.rs` (settle, reset, requeue, classify cache). E1.4 (run lock, czbtoavif guard) is in
  `crates/xdis/src/guard.rs`.
- Checked against czbtoavif on a copy of a 52-page Dekai book: all 52 AVIF members are byte-identical, with the
  same names, timestamps, attributes and archive comment.
- A run whose units all commit or skip is `completed`, and its staging is removed; the same command later starts
  a new run, which the classify cache makes cheap. A run with failed units stays `active`, and rerunning it
  retries the failed units.
- Retries follow E5.3 in process: transient up to 5 attempts with 2/4/8/16 s backoff, deterministic once more,
  capability at once.
- Packing fails an archive whose central directory repeats a name: the zip reader keeps one entry per name, so a
  raw copy would drop members.

Step 3 notes:
- Encoding runs in `xdis worker --stdio` (`crates/xdis/src/worker.rs`), started by the coordinator in its own
  process group (`session.rs`). Protocol types are in `crates/xdis-proto`; `crates/xdis-transport` has the
  `Transport` trait and `LocalTransport`. Leases carry the session id; late messages with an old epoch are
  ignored; a session that goes quiet for 15 s or closes its channel is ended and its tasks requeued uncounted;
  a lost local worker is restarted with backoff, and five sessions in a row that finish nothing stop the run.
- Task deadlines are `--page-timeout` (120 s) × pages; an expired task is cancelled and retried as transient.
- E7: the first Ctrl-C or SIGTERM drains (`--drain-timeout`, 120 s), the second aborts, the third exits 130 at
  once. An interrupted run exits 130 and stays active. E7.3 runs 8 random trials in `cargo test`, not 500; run
  `random_interrupts_always_resume` with a larger count before the full-library run.
- Stopping a session closes its channel first, so the worker kills its encoders' process groups; only a worker
  that does not exit within 4 s is killed with SIGKILL, which cannot reach encoders it started. The E3.2 test
  with `ssh localhost` waits for step 5.

Step 4 notes:
- Publishing goes through a `commit_intents` row (`CommitIntent` in the ledger), written in the same transaction
  that moves the unit to `committing`; settling a unit deletes it. On start, every intent is resolved before
  anything else (E6.3), in `Driver::recover_commit`.
- `XDIS_TEST_CRASH_AFTER_COMMIT_STEP=N` aborts right after step N of E6.1; `a_crash_at_any_commit_step_is_recovered`
  covers all six steps, in place and with `--output`.
- E1.3: leased tasks return to `staged` and `incoming/` is cleared on start (step 2); done chunks are checked
  against their manifests when their unit is reopened, and damaged ones are encoded again; done chunks the
  ledger does not know are adopted when their task comes up; staging of settled units is removed.

Step 5 notes:
- ssh workers come from `xdis.toml`; `--worker NAME` (repeatable) picks some. A worker is reached, given xdis
  (E11.1) and started on its own thread (`connect_remote` in `comics.rs`), so an unreachable host never holds up
  the run. It is retried every 5 s, doubling to 60 s, for as long as the run lasts (E5.4); the local worker keeps
  the five-failures limit.
- Pipeline (E4.3, E4.4): a remote task is leased as `pushing`, pushed in a batch, sent as `run_task`
  (`queued`), and on `task_done` pulled (`pulling`, the files named by the worker's manifest plus
  `manifest.json`), then checked against the manifest exactly as local output is. At most 2 pushes and 2 pulls
  per worker; each runs on its own thread and reports as an event. An `Unknown` transfer is only trusted if the
  check passes. `release` follows every pull and every failure, and a draining remote worker waits for its
  releases before it exits, because exiting deletes its scratch.
- `XDIS_SSH` replaces the ssh client. The end-to-end tests in `crates/xdis/tests/comics.rs` (section "ssh
  workers") use a stand-in that runs the "remote" side here, with the real xs-rs; they cover the deploy, a
  remote-only run, both workers together, an unreachable host, a worker killed mid-run (reconnected), and Ctrl-C
  once and twice. They skip without `~/.local/bin/xs-rs` (or `XDIS_TEST_XS_RS`).
- xs-rs writes its JSON records on stderr; `~/.local/bin/xs-rs` is still `xs-rs-xdis-1` (f8759509), from before
  the XDO-02 commit, so pushes have no `file` records and failures no `error` records. xdis needs neither.
- Not done, needing a reachable second host: E3.2's test with real ssh, E4.3's utilization measurement, E5.4's
  link-drop test with real ssh, the macOS source build (written, never run), and E12.2's fault injection beyond
  killing the worker. The unknown-host-key test (E4.2) uses this machine's sshd and passes in well under 1 s.
- On this machine `/tmp` is a tmpfs with a per-user quota that other sessions nearly fill; when it runs out,
  tests fail with "ledger database error: disk I/O error". Run `TMPDIR=$PWD/target/tmp scripts/check.sh` then.

Step 6 notes:
- The fingerprint is `crates/xdis/src/fingerprint.rs`: flat `name → value` fields, and the ID is the first 16 hex
  digits of the xxh3-128 of their canonical JSON. The git revision comes from `crates/xdis/build.rs`
  (`XDIS_GIT_REV` overrides it; the source deploy passes the coordinator's). Calibration
  (`xdis_jobs::comics::calibrate`) encodes the three images in `crates/xdis-jobs/calibration/` in well under a
  second; the gray-ICC JPEG fails in avifenc and takes the magick fallback.
- Workers send the fingerprint with `hello_ack`. They recheck the cheap part every `XDIS_FINGERPRINT_INTERVAL`
  seconds (default 600) and send `fingerprint_changed` when it moves; a reconnect is a new `hello_ack`.
- The coordinator side is `crates/xdis/src/comics/mismatch.rs`. The baseline is the first fingerprint of the run
  (`runs.baseline_fingerprint`); decisions go in `approvals` (accept, exclude, baseline). Schema v2 adds
  `runs.mixed_chunks` for the E8.6 answer.
- Blocking differences exclude the worker without asking. Without a terminal, confirm differences exclude it and
  print the `--accept-mismatch` ID; with no worker left, xdis exits 3. `XDIS_TEST_ASSUME_TTY=1` makes the tests
  interactive. Lines typed before a question is open are kept for the next one, as at a terminal.
- E8.5: results from a worker whose fingerprint is not approved are held in memory (the task stays leased), then
  accepted on `a`/`b` or requeued on `e` or if the worker is lost; nothing is held in the ledger across a crash.
- E8.6 asks before packing an archive whose chunks differ in calibration output; `r` encodes the chunks that
  differ from the baseline again, only on baseline-like workers. Without a terminal, mixed archives are kept.
- `xdis doctor` (E8.4) is left for step 7, with the other commands of E10.
- The end-to-end tests are in `crates/xdis/tests/comics.rs` ("Mismatch detection"); the fake avifenc reads
  `XDIS_FAKE_VERSION`, `XDIS_FAKE_VERSION_FILE` and `XDIS_FAKE_PREFIX`.

Step 7 notes:
- The display is `crates/xdis/src/display.rs`. Every line the coordinator prints goes through `Display`, which
  erases the live block, writes the line, and lets the main loop redraw the block from a `Snapshot` at most
  every 200 ms. The block stays away while a prompt waits for its answer. The width comes from `COLUMNS`
  (default 100): reading the terminal size needs an ioctl, and unsafe code is forbidden. `XDIS_DISPLAY=live` or
  `lines` overrides the terminal check, and `XDIS_STATUS_INTERVAL` sets the summary-line interval (default 10 s).
  The run state shows Running or Draining; an abort is immediate, so it has no row of its own.
- Unit rows count tasks (chunks), not pages: the coordinator learns that a chunk finished, not each page.
- The run log is `<state dir>/logs/<run>.log` (beside `xdis.db`): every displayed line with a UTC timestamp, a
  header with xdis's version and git revision, and with `-v` a line per lease and per task result. It is written
  directly rather than with `tracing`, which would have added a dependency for the same file. Worker stderr comes
  back as a session event and is shown with a `[name]` prefix.
- `xdis status [RUN]` reads the ledger read-only. It reports "running now" when the tree's run lock is held,
  units and tasks by state, bytes converted, each worker's sessions, done tasks and fingerprint decision, and the
  failed archives.
- `xdis doctor [--worker NAME]` (`crates/xdis/src/doctor.rs`) starts a session on every worker, deploying to ssh
  workers as a run does, and prints each fingerprint. It compares them with the first worker that answered, and
  sends 64 KiB to each ssh worker and back through xs-rs. It exits 1 if a worker cannot be reached or used, or
  if a probe fails.
- `xdis clean RUN` asks first (`--yes` skips the question, and is required without a terminal). It refuses while
  the run lock is held, and an active run needs `--abandon`. It removes `<root>/.xdis/runs/RUN` and
  `<scratch>/RUN` on every ssh worker in the config.

Step 8 notes (E9):
- `xdis run command --job job.toml INPUT (--output DIR | --in-place)`; `docs/job.example.toml` documents the
  file (`crates/xdis/src/job.rs` parses it). The run's options record the job file's xxh3, so a changed job
  starts a new run.
- One driver runs both jobs: `Options.job` is `Job::Comics` or `Job::Exec`, and `crates/xdis/src/comics/task.rs`
  holds what differs (the task spec, its timeout, the output check, which files to pull, staging and packing).
  The worker side is `crates/xdis-jobs/src/exec.rs`, which `xd` (E13) reuses: it runs an argv with no shell in
  the task's input directory, substitutes whole `{input}`/`{output}` arguments, runs `verify`, and writes a
  manifest. It can also collect the new and changed files under its working directory.
- Staging hard-links the input into `tasks/0/` (copying across filesystems). The link changes the source's
  ctime, so the unit's stamp is recorded again after staging (`Ledger::set_unit_stamp`); size, mtime and inode
  must be unchanged.
- Publishing goes through E6. `--output` links the result without replacing anything. `--in-place` replaces the
  input when the output has the same extension, and otherwise writes the output beside the input without
  replacing anything.
- A non-zero exit or a failing `verify` is a deterministic failure: the file is tried twice, then fails alone.
- Workers are started with `--job exec --tool …`. Their fingerprint then covers only the job's tools (path, plus
  the first line of `--version`, or `-version` for ffmpeg). It has no calibration, and a missing tool is
  blocking.
- E9.2:
  - Heartbeats carry `scratch_free` and `scratch_total` (`statvfs` of the session's scratch). They are
    optional fields, so an older worker still parses. A worker sends its first heartbeat right after
    `hello_ack`, and the coordinator pushes nothing to an ssh worker before that.
  - A push that would leave less than 10% of the worker's scratch free waits, and the run log says
    `<worker>: waiting for scratch space: …` once. The estimate is the last reported free space minus the
    pushes started since that heartbeat.
  - A whole-file job (command, xd) keeps at most `slots` files of 1 GB or more in a worker's scratch. Smaller
    files keep the 3 × slots prefetch (1.5 × until 2026-12-08).
  - A push whose largest file is 1 GB or more runs xs-rs with `-j8` (xs-rs splits one large file across
    streams).
  - Tested: the protocol fields, the stream count, and a run that waits on a full worker until the test makes
    room (`XDIS_TEST_SCRATCH_SPACE_FILE`). Not tested: the 1 GB slot cap (it needs files that size).
  - Not done: `--direct`. This xs-rs build has no such option, and whether it helps can only be measured on
    the 1 GbE link to apollo. The 10% reserve and `-j8` should be checked there too.
- A completed run's inputs are not remembered: rerunning `--in-place` with the same extension converts again,
  as `fd -x` would. With `--output`, or another extension, files whose output exists are skipped.

Step 8 notes (E13, `xd`):
- `crates/xdis/src/xd.rs` (the `xd` binary is `crates/xdis/src/bin/xd.rs`). It parses its own arguments (E13.1),
  runs fd with `--print0`, and drives the same run as `xdis run command`, with `Job::Xd`. Workers run the
  `exec` job. The fd binary is `coordinator.fd_path`, or `fd` on `PATH`.
- Placeholders follow fd 10.5.2 (`xd::expand`). The table test runs the real fd over 96 names (spaces, a
  newline, leading dashes, dotfiles, `a.tar.gz`, `..y`, `x.`, braces) in six directories, with an implicit root,
  a subtree and an absolute root. A non-UTF-8 name is included only where the filesystem accepts it. The test
  directory's filesystem here refuses one, so that case has not run.
- A remote task's input is linked to `tasks/0/<path as fd printed it>` (an absolute path loses its leading `/`)
  rather than `<scratch>/xd/<task>/root/`. The worker runs in `tasks/0`. Anything that is not a regular file
  (a symlink or a directory) runs only on the local worker. `--xd-dry-run` shows `local` or `any worker` for
  each command.
- Publishing a new file is a no-replace hard link (copying across filesystems). Identical content already there
  counts as published. A changed input is replaced only when its stamp is unchanged. Any other case is a
  conflict: the unit fails, the message names the staged copy, and the exit status is 1. Deletions are
  reported, and applied only with `--xd-apply-deletes`.
- The tests run `fd -x` and `xd -x` on copies of the same tree with the five E13.9 templates, in three setups:
  local `-j 2`, `--xd-hosts far=2` (everything on the fake-ssh worker), and the default split. Each setup
  compares the trees, the sorted stdout and stderr lines, and the exit status. Further tests cover a conflict, a
  dry run, plain fd passthrough, and a Ctrl-C followed by `resuming: N of 8 done` and a rerun after completion.
- Limitations:
  - A path that is not UTF-8 fails on its own (`xd: <path>: the path is not UTF-8 …` on stderr, exit status 1):
    task specs are JSON. The other files run.
  - xd prints a failure line on stderr only when the command could not say why itself (staging, a lost
    worker, a timeout), so failing commands print exactly what they print under fd.
  - Publishing does not write E6 commit intents. A crash between pulling and publishing leaves the result in
    `.xdis` staging, and the rerun runs that command again.
  - Results under `./.xdis` (the run's staging, in the current directory) are never passed to commands.
  - E13.8's argv[0] fingerprint is the E9 tool fingerprint (`--tool`): the resolved path and the first line of
    `--version` or `-version`. A program missing on a worker blocks. A template whose argv[0] contains a
    placeholder has no program fingerprint.
  - The real apollo and Mac runs are step 9.

Step 9 notes (2026-12-08, rehearsal of E12.3):
- apollo is reachable over the 10G link as `apollo` and is set up (`docs/hosts.md`). The Mac is down.
- Set: copies of 5 Dekai archives (Zombie… to Zomviguarna, 303.7 MiB, 770 pages, the largest 222 MiB) in
  `target/rehearse`, never the live tree. Workers: local with 2 slots (czbtoavif was using this machine), and
  apollo with 20.
- Reference run: 51 s, 303.7 MiB → 187.3 MiB, apollo at 20/20 for most of it. Interrupted run: abort (two
  Ctrl-C, exit 130), drain (one Ctrl-C, exit 130), apollo's worker killed (reported lost, reconnected after
  5 s, run finished), resuming each time. Every archive verifies, with names and order as in the source.
- Found and fixed:
  - In-place `.zip` conversion wrote a `.cbz` beside the original (a step 8a regression).
  - The display counted queued and transferring tasks as busy.
  - ssh control sockets passed the Unix socket path limit under a deep state folder.
  - The runbook's Dekai path was wrong.
- Byte identity: two pages (of 770) differed between the runs, each encoded on a different host. Cause:
  CachyOS's build of libavif 1.4.2 on this machine and Arch's on apollo encode some pages differently.
  aom's version (3.15.2 or 3.15.3) and libyuv make no difference, and loading this machine's
  `libavif.so` on apollo gives identical bytes. The three tiny calibration images did not show this, so
  a 256×256 synthetic texture was added to the calibration set. It does show the difference: doctor now
  reports apollo as not byte-identical. ghostscript was installed on apollo so the sRGB profile matches
  (it fixed the gray-ICC calibration).
- Byte identity is settled. The operator chose to match: apollo now runs this machine's CachyOS libavif
  build, and all four calibration images agree (`docs/hosts.md`).
- The 50-archive run (`/mnt/raid6/xdis-accept`, block-cloned copies; Detective Conan, 23.8 GB and 24,391
  pages, plus 49 random archives from M to Z, 4.4 GB) was tried three times. It could not finish while
  `tank` was saturated:
  - a scrub since 2026-12-07 08:53 (52%, ~27 h left);
  - czbtoavif;
  - another session's benchmark, whose `sync` blocked for 36 minutes;
  - a `du` stuck for 23 h.
  ZFS writes ran at about 12 MB/s (one ~75 MB transaction group every 6–7 s). The coordinator's main
  thread sat in one ZFS call for over 30 minutes, with every thread holding an `.xdis-part` open and none
  moving a byte. Not even a third Ctrl-C's exit could complete.
- Fixed from those attempts:
  - Workers were declared lost when the loop stalled. Liveness now comes from the reader thread
    (`Session::quiet`), with a test.
  - Two Ctrl-Cs merged into one while the main thread was in uninterruptible sleep. SIGINT and SIGTERM
    are now taken only by the signal thread, with a test.
  - A library change (such as libavif) was invisible to the mid-run fingerprint check (E8.5). `ldd` now
    covers the libraries, with a test.
- Still to do for E12.3 proper, with `tank` otherwise quiet (no scrub, no czbtoavif):
  - The 50-archive run and its interruptions (`docs/acceptance.md`).
  - Throughput against czbtoavif.
  - The cable pull, done by hand.
- Done as a follow-up: the coordinator's loop no longer does slow filesystem work on the input pool.
  On a saturated pool, that work froze the display and the dispatch of new work, while the encoders
  kept going.
  - The pack thread makes the part durable (permissions and fsync).
  - The loop only records the E6 intent. The commit (source recheck, rename or link, directory fsync)
    runs on its own thread and reports back with `Published`.
  - Staging directories are removed on a thread (`Cleaned`). The run does not end while removals are
    still running.
  - What is left on the loop is one `stat` of the destination per archive at planning, and sizing
    staged inputs, which live in the state directory.
  - Test: `slow_commits_do_not_hold_up_the_run`, where four commits of 3 s each overlap
    (`XDIS_TEST_SLOW_COMMIT`). The E6 crash test still passes.

Step 10 notes (2026-12-08, the full Dekai run):
- The user asked for this czbtoavif run to be done with xdis instead, using all 12 cores of apollo and 8
  cores in total here:

  ```
  ./czbtoavif --in-place '/mnt/raid6/comics/Dekai Manga Archive [Fall 2020]' --jobs 4 --comics 4
  ```

  The user started it before the 50-archive E12.3 run (step 9). That run is still waiting for a quiet
  `tank`, but its rehearsal passed, and both hosts encode the calibration images byte for byte the same.
- New for this run: `[coordinator] cores = N` and `xdis run --cores N` (`crates/xdis/src/cpus.rs`).
  - Before it starts anything, the coordinator pins itself to N physical cores (both SMT threads of
    each). The local worker, the encoders, packing, verification and xs-rs inherit that.
  - Cores that share an L3 cache are taken together, starting from the last group. On the 7950X,
    `cores = 8` is the second CCD (CPUs 8-15,24-31), which leaves the CCD with CPU 0 to the desktop.
  - The local worker's automatic slots follow the pinned CPUs: 16 threads minus two is 14 encoders.
  - `xd` honours the setting too.
  - Tests: unit tests for the choice, and `cores_keep_the_encoders_on_that_many_cores`, which reads
    each encoder's `Cpus_allowed_list`.
- How czbtoavif's options map to xdis:
  - `--comics 4` became `--open-units 4`: at most 4 archives planned and staged at once. The user
    raised it to 16 (xdis's default) once 4 turned out to leave apollo idle (see "Apollo's idle
    gaps" below).
  - `--jobs 4` (pages encoded at once) is replaced by what the user asked for: on apollo, the slots it
    reports (24, all 12 cores); here, the 14 automatic slots inside the 8 pinned cores.
- The config is `~/.config/xdis/xdis.toml`:

  ```toml
  [coordinator]
  xs_rs_path = "/home/sanjee/.local/bin/xs-rs"
  cores = 8

  [[worker]]
  name = "local"
  kind = "local"

  [[worker]]
  name = "apollo"
  kind = "ssh"
  host = "apollo"
  ```
- The command runs in the Terminal panel's "xdis Dekai" tab, from `~/Projects/xdis`:

  ```
  target/release/xdis run comics-avif --in-place '/mnt/raid6/comics/Dekai Manga Archive [Fall 2020]' \
      --open-units 32 --accept-mismatch a36e1955202afff0 --accept-mismatch 860761fca57dc711 \
      --accept-mismatch b0c3834ab5b1f9b3
  ```

  - Since 2026-12-09 02:26 (local) on build e23e9ce (`xdis view`), with these IDs for local, apollo and
    windows. The run's view also shows on apollo's TV (docs/hosts.md).

  - Since 2026-12-08 21:00 (local), with a third worker, `windows`: the 7950X downstairs, through WSL2,
    at 22 slots and about 80% of that machine (`docs/hosts.md`, `plan-windows.md`). The three IDs are
    for build 573237a: local, apollo and windows.

  - `xdis doctor` shows apollo's fingerprint differing only in version strings (dav1d, aom and
    ImageMagick patch levels). All four calibration images are identical.
  - The ID includes `xdis.git`. After a rebuild, run `xdis doctor` again for the new IDs. The run keeps
    its first baseline, so this machine's own worker needs accepting as well as apollo.
  - Only one session should start or stop the run. Two sessions restarted it independently on
    2026-12-08 with different settings.
  - Resume with the same command. The first Ctrl-C drains, and a second aborts.
  - The ledger is `~/.local/state/xdis/xdis.db`, on the `zpcachyos` pool, not `tank`.
  - Don't `pacman -Syu` apollo during the run: it would revert the CachyOS libavif (`docs/hosts.md`),
    and the fingerprint check would then stop apollo mid-run (E8.5).
- When it started, `tank` was still busy with its scrub (58%, about 23 h left) and another session's
  xs-rs benchmark.
- What the first start showed, and what changed because of it:
  - The scan read each directory and stat'd each archive one at a time. After 12 minutes it had not
    finished, and every resume rescans. It now uses 16 threads (`walk`, `stat_all`) and finished in
    a few minutes: 28,858 archives. Test: `the_parallel_scan_finds_what_a_plain_walk_does`.
  - A Ctrl-C during the scan did nothing until the scan ended, because the signal thread started with
    the loop. It now starts first, and a Ctrl-C before any work has started exits at once (130).
    Test: `ctrl_c_during_the_scan_stops_at_once`.
  - The first (serial) start was killed during its scan, before any work, and the run resumed with
    the new build.
- The first minutes of the run:
  - 251 archives were skipped, because they had already been converted by earlier czbtoavif runs.
  - Local: 14 of 14 slots busy, every encoder on CPUs 8-15,24-31. Apollo: 18-22 of 24 busy. About
    800-1,000 pages a minute in total, with `tank` still scrubbing.
  - The failures so far are bad pages in the source archives, so the originals are kept, as
    czbtoavif would keep them. Examples: a PNG with a broken signature, a GIF named `.jpg`, and a PNG
    whose `iCCP` comes before `IHDR`. `xdis status` lists them, and
    `.xdis/runs/<run>/errors.log` has the encoder's own message.
  - One failure is in verification: `avifdec` says "BMFF parsing failed" for ARK's
    `c001 [SecretScans]/006.jpg`. That page is 720x40229. avifenc encodes it, but libavif refuses to
    decode anything taller than 32,768 by default ("dimensions are too large"). czbtoavif has the
    same check, and readers built on libavif would refuse the page too, so keeping the original is
    right.
  - The worker rows count only tasks that were sent and not yet finished, so an ssh worker can show
    as briefly idle (1/24) while its pulls finish. That happened even while apollo was running 22
    encoders at 97% CPU.
- After 14 minutes and 1,423 archives, none had been converted: 1,372 were skipped and 51 failed.
  That is not a fault.
  - The earlier czbtoavif runs got through roughly the B's. B archives are already AVIF, and
    everything sampled from D on is still original.
  - What is left before that point is mostly what czbtoavif failed on too. czbtoavif fails a book
    when any page fails and keeps the original, and xdis keeps the same rule. The pages it fails on
    include CMYK JPEGs ("Unsupported color conversion request"), GIF or other files named `.jpg`,
    and corrupt PNGs.
  - Real conversions start past that point.
- The live view (requested 2026-12-08: "a detailed progress view that shows btop like statistics for
  both machines", styled after xs-rs):
  - Workers send `FromWorker::Host` every `STATS_SECS` (1 s), from `crates/xdis/src/host.rs`. A
    sample has per-CPU use, clock, temperature (k10temp, coretemp or a thermal zone), load, memory
    and swap, network rates (virtual interfaces left out) and disk rates (whole disks only, not
    partitions, md or dm). It also has uptime and the CPUs xdis may use. A machine without `/proc`
    sends none.
  - `crates/xdis/src/view.rs` draws the run: state, elapsed time, and an estimate of what is left
    from the last 10 minutes of settled archives, shown after 2 minutes. Then the progress bar and
    the bytes converted.
  - Then a panel per machine: CPU model, threads and uptime; a sparkline of CPU use over the last
    240 samples; average use, clock, temperature and load; a meter per CPU, numbered down the
    columns like btop, with xdis's own CPUs bright; memory and swap; network and disk; and xdis's
    slots, pages a minute and transfers. Then the open archives.
  - The look started as xs-rs's (`rs/xs-rs/src/progress.rs` on the xs-rs branches). On
    2026-12-08 it became greyscale with crimson bars ("i also want the color to be a more crimson
    red"; bars "more minimalistic like the latest version of pip"; "remove almost all color and
    make it greyscale, except for progress/activity/temperature bars that are crimson red. Any
    temperatures reported should use a green to red scale"; "use different shades of grey"):
    - every bar is pip's thin `━` line with half cells, crimson (220,20,60) where filled on pip's
      grey23 track, the per-CPU and memory meters included; CPU history is a braille line (⣀⣤⣶⣿);
    - text is in shades of grey: names brightest, then text, times, sizes, rates, labels, borders;
      percentages brighten with load;
    - temperatures go green, amber, red by how close each sensor is to its limit;
    - xs-rs's palette detection (NO_COLOR, TERM, COLORTERM), ASCII when the locale isn't UTF-8,
      and one synchronized update per redraw (`?2026h`/`?2026l`).
  - The size comes from the terminal (`terminal_size`). When the screen is short, the per-CPU meters
    go first, then the panels become one line each, then fewer open archives are shown.
  - Pipes still get the summary line every 10 s.
- Denser, with temperatures (asked 2026-12-08: "can we make it even more information dense and
  include things like temperature"). `HostStats` gained fields with serde defaults, so a worker of
  the previous build still decodes.
  - Temperatures: the CPU (k10temp/zenpower Tctl, Intel's package, else a board chip's CPU sensor
    such as nct6687's "AMD TSI", else a thermal zone), each CCD, the GPU's edge, each NVMe drive,
    the hottest DIMM and hard disk with how many there are, and NICs that have a sensor. Each is
    graded from where its kind runs cool to its limit.
  - The CPU line adds pressure stall (cpu, mem, io: some avg10) and the title adds running/total
    tasks. The core grid shows each CPU's clock beside its meter.
  - Memory adds the page cache and the ZFS ARC. Network adds the busiest interface and its link
    speed; disks add the busiest disk's busy time (`io_ticks`) and how many there are.
- Full screen with ratatui, on black (asked 2026-12-08: "can you make it look like a TUI application
  with ratatui with a full black background"), in `crates/xdis/src/tui.rs`:
  - On a terminal the coordinator draws in the alternate screen, every cell on black, with rounded
    crimson boxes: the run; one box per machine, side by side from 192 columns; the open
    archives; and the log. Only changed cells are sent, in one synchronized update.
  - There is no raw mode, since the coordinator never reads keys, so Ctrl-C is still SIGINT.
  - Log lines go to the log box. A question (a line without its newline, such as the mismatch
    prompt) steps out of the alternate screen, replays the last 12 lines, and comes back once the
    answer is in.
  - On the way out the last 40 lines are replayed into the scrollback; the run log has them all.
    A Ctrl-C exit and a panic restore the terminal.
  - When the screen is short, the per-CPU grid goes first, then each machine becomes one line.
  - `XDIS_DISPLAY=live` keeps the inline view, and so does `xd`, whose commands' output must stay
    on screen.
  - ratatui 0.30 is used without its default features, crossterm only.
- Apollo's idle gaps (asked 2026-12-08: "sometimes the 12core machine goes idle, this is not a
  network thing is it?"): not the network. Sampled every 3 s for 4 minutes, the 10G link never went
  above 16 MiB/s, and when apollo went idle, so did this machine's encoders.
  - One bad page fails a whole archive (czbtoavif's rule). xdis then cancels every task of that
    archive still in flight. For "Ah! My Goddess" that was page 3,951, after 406 tasks, and the 38
    tasks running on both machines were all its own.
  - With `--open-units 4`, the next archives then had to be planned (read and extracted on the
    scrubbing `tank`) before anything could be sent. That left both machines idle for 15-45 s, twice
    in 4 minutes.
  - With `--open-units 16`, planning keeps ahead, and both machines stay full (apollo 24/24 at 99%).
- A queue on apollo's disk (asked 2026-12-08: "between comics it seems there is a lot of lag before
  apollo works. can we buffer a queue of things to encode in a cache on apollo so it never idles"):
  - Sampled every 3 s for 2 minutes at `--open-units 16`, apollo dropped to 0 encoders for about
    20 s at a time, and the local encoders fell to 2-6 at the same moments. The coordinator had run
    out of planned tasks while the next archives were read from the scrubbing tank. The few tasks
    that appeared went to the local worker first, so apollo emptied before it did.
  - Each ssh worker now keeps 3 × its slots pushed or queued (`REMOTE_DEPTH`; was 1.5 ×). On
    apollo that is 24 running and 48 waiting in `~/.cache/xdis`. The scratch-space limit still
    applies.
  - Archives open until the work queued, in flight and being planned covers every worker's full
    queue plus 2 × all slots (`READY_AHEAD`; was 2 × slots in all, in flight included). Here that
    is 14 + 72 + 76 = 162 tasks.
  - When tasks are scarce, ssh workers are filled to their slots first, then the local worker, then
    the ssh workers' queues.
  - A task's deadline (120 s a page) restarts when the worker starts it, since it may wait in the
    queue first.
  - The run was restarted at 619c6fc with `--open-units 32` (16 bound while most open archives were
    still being planned), accepting 774dacf2568d10f8 (local) and 0c582d8971e350ff (apollo).
  - After the restart both machines starved for about 5 minutes. The resume re-checks staging and
    plans up to 32 archives at once, and the run's staging (`.xdo`, 6.3 GB) is on tank, which the
    scrub keeps at 99% busy. The coordinator's loop was in disk wait, and pushes to apollo ran at
    7 MiB/s. From then on apollo held 22-24 encoders and the local worker 13-14.
  - Found on the way, not changed:
    - apollo's KDE indexer, `baloo_file_extractor`, had written 10.5 TB since boot, most likely
      indexing the scratch churn in `~/.cache/xdis`. Excluding that folder (or turning Baloo off)
      on apollo is the user's call.
    - Staging on a fast local disk instead of beside the library would take most of xdis's I/O
      off tank: planning would read each archive once, packing would write the result once, and
      the extraction, pushes and packing reads would not touch tank.
- Failures are final, and recorded by hash (asked 2026-12-08: "if there are failures, i want it
  hashed and marked somewhere to be processed at a later time", and "Ctrl-C and restarting shouldnt
  try reencoding failures"):
  - Before, a resume reset every failed archive to pending (`reconcile`), so a Ctrl-C and restart
    encoded them all again. The restart with `--open-units 16` did that to about 60 failures.
  - Now a failed archive stays failed across a resume while its size and mtime are unchanged. A
    changed (repaired) file is encoded again.
  - Ledger V3 adds `failures`, shared by all runs: job, path, size, mtime, error, run, and the xxh3-128
    of the whole file. The hash is read on a thread after the archive fails, two at a time. Failures
    recorded without one (by an older xdis, or a run that stopped first) are hashed at the next start.
    The migration carries failed units over.
  - Every run, new or resumed, leaves the files in the record alone ("failed before (not
    retried)"). It says how many at the start, and forgets a file once it converts.
  - `xdis failures` lists them (`--tsv` for scripts: job, xxh3, size, mtime_ns, failed_at, run, path,
    error). `--retry-failures` encodes them again.
  - A run with failures stays active, and keeps its `errors.log`. The exit code is 1 only when this
    invocation had new failures. `xd` is not affected: like fd, it runs every command each time.
  - Tests: `a_failed_page_keeps_the_original_and_is_not_encoded_again` (resume, `--fresh`,
    `--retry-failures`, the record and its hash), `a_changed_file_is_no_longer_a_known_failure`,
    and ledger tests for the record and the V3 upgrade.
  - The roughly 60 failures the restart had reset were put back by hand, from the run's
    `errors.log`: 51 archives, after a backup to `~/.local/state/xdis/xdis-before-restore-20261208.db`.
    The next start reported "51 files failed before and are left alone", and the record then held
    95, all hashed.
- Pages the encoders would refuse now fail their archive at planning (asked 2026-12-08, after
  "Black Bird" failed on page 3,815 and left apollo with 1-3 encoders for 25 s):
  - `crates/xdis-zip/src/check.rs` follows each page's JPEG markers or PNG chunks as it is
    extracted, which reads every page anyway, so it costs no extra reads. The first refused page
    fails the archive before any task is sent, with its page number and the reason.
  - It refuses only what the run's `errors.log` showed, matched to the encoder's own message:
    - not a JPEG or PNG at all, such as a GIF or BMP named `.jpg` ("Unrecognized file format");
    - a CMYK (4-component) JPEG ("Unsupported color conversion request"). Their ICC profiles
      run to 9-12 APP2 segments, so the markers are followed as a stream rather than read from a
      fixed head;
    - a second SOI before EOI, a JPEG cut short with another started ("two SOI markers");
    - a PNG whose first chunk is not IHDR ("iCCP: missing IHDR"), or that ends before IEND
      ("Read Error");
    - a page over libavif's default decode limits (32,768 a side, 16384x16384 pixels), which
      avifenc encodes but avifdec refuses when the result is verified ("BMFF parsing failed").
  - Checked against the run: of the 46 recorded failures that reached an encoder, 41 are now
    refused at planning, each for the reason the encoder gave. The other 5 need the page decoded:
    damaged PNG data ("bad adaptive filter value", "invalid distance too far back") and XMP that
    avifenc cannot parse. All 30 pending archives sampled at random pass, with no false positives.
  - Tests: the checker's unit tests, `a_page_the_encoders_would_refuse_fails_extraction`, and
    `an_unreadable_page_fails_its_archive_before_any_encoding`. The test pages now carry a
    minimal JPEG header.

1. **E0** (skeleton, prerequisites, config) and **E1.1–E1.2** (ledger). *Done in code:*
   - The workspace and `scripts/check.sh`.
   - `crates/xdis/src/config.rs` and `docs/xdis.example.toml`.
   - `crates/xdis-ledger` (schema v1, typed states, leases, run identity, and a SIGKILL crash test).
   - `xdis run comics-avif`, which records or resumes a run but converts nothing yet.
   - `xdis runs`.
2. *Done.* **E2.1–E2.3** and **E2.5–E2.6** with local execution only (`execute` called in process). This replaces
   czbtoavif on one host and proves the ZIP port against the reference.
3. *Done.* **E3 plus E4.1 (LocalTransport) plus E5**: a real local worker process with leases. **E7** goes in now, not
   later, because every later piece must respect the drain and abort states.
4. *Done.* **E6** (commit intents) and **E1.3** (reconcile), with fault injection.
5. *Done, except what needs a second host.* **E4.2–E4.4** (XsRsTransport), after XDO-01 and XDO-02 land in
   xsyncv4, then **E11** (self-deploy) and **E5.4**. XDO-03 and XDO-04 must pass before the full-library run.
6. *Done (`xdis doctor` came with step 7).* **E8**: mismatch detection and prompts.
7. *Done.* **E10**: the display and the remaining commands, including `xdis doctor` from E8.4.
8. *Done, except `--direct` (E9.2).* **E9**: the command job, then **E13** (`xd`), which reuses its `exec` implementation.
9. **E12.3**: real acceptance, then the full Dekai run. The runbook is `docs/acceptance.md`. *Rehearsed,
   not yet passed* (see the step 9 notes).
10. **The full Dekai run with xdis**, in place of `czbtoavif --in-place … --jobs 4 --comics 4`, with all of
    apollo and 8 cores here. *Started 2026-12-08* (see the step 10 notes).

Do not start the full-library run until E7.3, E6.3 and E12.3 pass.

## 7. Non-goals for v1

- More than one job per run, or several concurrent runs sharing workers (§9).
- Workers that cannot be reached by SSH from the coordinator, workers that start their own connections, and
  automatic discovery.
- Windows workers. macOS (arm64) is supported as a test worker; production runs are expected on Linux.
- Chunked encoding of a single media file (§8).
- A web UI.

---

## 8. v2 design note: chunked ffmpeg encoding

**Goal:** use both machines on **one** long video, as av1an does. A slow AV1 preset on a single file leaves one
machine idle under E9. The unit stays one source file, and the tasks become segments of it.

### Pipeline

1. **Probe (coordinator).** Run `ffprobe` to get streams, duration, frame rate (CFR or VFR), the keyframe list
   (`-skip_frame nokey -show_entries frame=pts_time`), HDR side data and the source frame count
   (`-count_packets`).
2. **Choose split points.** Prefer scene cuts (`ffmpeg -vf "select='gt(scene,0.4)'"`, or the `av-scenechange`
   crate) that are also source keyframes. Merge neighbors to reach 10–60 s chunks. With no scene detection, use
   keyframes alone. Cutting only at keyframes means split points need no re-encode before the chunk encode.
3. **Split (coordinator, cheap).** Run `ffmpeg -i src -map 0:v:0 -c copy -f segment -segment_times … chunk_%05d.mkv`.
   This gives video-only, lossless segments. Verify that the sum of segment packet counts equals the source's.
4. **Encode (workers, one task per chunk).** Use the same encoder argv for every chunk, and force a keyframe at
   frame 0 (the default for a new encode). Use CRF or constant-quality modes only, because per-chunk bitrate
   targets break global rate control. Two-pass is per chunk and allowed. Pass HDR mastering metadata explicitly
   from the probe, because segments may lose it.
5. **Audio and subtitles (one extra task).** Encode audio once over the full file, or copy it. Copy subtitles,
   attachments and chapters at mux time.
6. **Concatenate and mux (coordinator).** Use the concat demuxer with `-c copy` over the encoded chunks, then mux in
   audio, subtitles, chapters and metadata from the source (`-map_metadata 0 -map_chapters 0`).
7. **Verify.** The output frame count equals the source's. The duration differs by at most one frame. No
   timestamps are non-monotonic (`ffprobe -show_packets` scan). Decode the first and last second of every chunk
   boundary (`-ss` around each boundary, `-f null`). Then commit through E6.

### Hazards to design for

- **Open-GOP sources and B-frame reordering:** segments cut at a non-IDR keyframe can reference earlier frames.
  Detect open GOPs at probe time and either cut only at IDR frames or decode-and-re-split with frame-accurate
  `-ss`/`-frames:v` (slower, exact).
- **VFR sources:** keep timestamps (`-fps_mode passthrough`) and check the timing at concat.
- **Edit lists and a non-zero start time:** normalize at split time and restore the start offset at mux.
- **Transport:** source chunks can be large. Push them as each is split, not all at once, and bound worker
  scratch with the free-space reports from E9.2.
- **Resume:** each encoded chunk is a task output in `done/`, exactly as with comics pages. A restart re-encodes
  only missing chunks.
- **Mismatch (E8):** calibration for video encoders is a 2-second built-in test clip encoded with the job's argv.
  Mixing encoder builds inside one file is far more visible than in comics. Default E8.6 to "re-encode the
  minority".

### What carries over unchanged

The ledger, leases, transport, commit protocol, Ctrl-C handling and mismatch handling all carry over. Chunked ffmpeg
is a new `Job` implementation (`ffmpeg-chunked`) plus two coordinator-side steps (split and mux) that run in
`plan` and `finalize`. No new infrastructure is needed.

## 9. v2: several jobs (open, to be discussed)

Not designed yet. Questions to settle with the owner:

- **Sharing:** one coordinator process serving several runs, or several coordinators sharing workers through a
  broker?
- **Fairness:** priorities, weights, or strict FIFO between jobs? Can a short ffmpeg job preempt the comics run?
- **Capacity:** per-job slot limits (for example, ffmpeg 1 slot = 8 threads versus avifenc 1 slot = 1 thread),
  which means slots need a weight.
- **Persistence:** a queue file or table of pending runs; `xdis queue add | ls | rm | reorder`.
- **Ctrl-C:** does one Ctrl-C drain everything, or only the foreground job? Is there a daemon mode with
  `xdis ctl drain`?
- **Mismatch prompts:** if two jobs need different tool sets, do the baselines become per job?

The v1 schema already keys everything by `run_id`, so these questions can be answered without a migration that
rewrites v1 data.
