# xdis backlog: a distributed GNU parallel

Written 2026-12-08. This is a backlog to choose from, not a plan. Promote an epic into `plan.md`, with its
acceptance criteria settled, before implementing it.

**Goal:** xdis runs any batch of commands across every machine it can reach, the way GNU `parallel` runs them on
one machine. It keeps what xdis has and parallel lacks: a ledger that survives crashes, leases that move work off
a dead host, atomic publishing of results, a check that every host runs the same tools, and a live view of
every machine.

Related documents:

| Document | What it covers |
|---|---|
| [plan.md](plan.md) | v1: the comics job, the `exec` job (E9), `xd` (E13), and the infrastructure under them. |
| [backlog-ffmpeg.md](backlog-ffmpeg.md) | Splitting ffmpeg work, including one video across machines, as av1an does. |

Each epic has a size: S (days), M (a few weeks), L (a month or more). Stories use plan.md's form: *As the
operator, I want …, so that …*, then acceptance criteria (AC).

---

## 1. What exists to build on

- **A unit, task, slot model** with a SQLite ledger (WAL), leases with epochs, heartbeats, retries by failure
  class, and resume after a crash (plan.md E1, E5).
- **The `exec` job:** one command per file, argv only (no shell), with outputs found by diffing a mirror
  directory, verified and published without overwriting (E9, E13.4).
- **`xd`:** fd's command line and placeholders (`{}`, `{.}`, `{/}`, `{//}`, `{/.}`), grouped output, fd's exit
  codes, and `-jN` split across hosts (E13).
- **Transport:** xs-rs over ssh with batching, prefetch and manifest checks (E4). Worker scratch is bounded by
  free-space reports (E9.2).
- **Workers:** started over ssh with no daemon. They deploy themselves (E11), report fingerprints (E8) and host
  statistics, and take `cores` limits.
- **Commit protocol:** intents, recheck of the source, and rename (E6).
- **Ctrl-C:** drain, then abort, then exit (E7). **Live view:** the full-screen TUI (E10).

What is missing: the unit is always a **file found by a scan**. GNU parallel's unit is an **argument tuple** from
any source: a list, stdin, a file, or a cross product. Most of this backlog generalizes that.

## 2. Principles

1. **Command-line compatible where it is cheap.** A GNU parallel command line that uses common options should
   run unchanged under the new front end. Where xdis differs on purpose, it says so in `--help` and in a
   compatibility table (P12).
2. **Distributed by default, local when it does not matter.** A run with only the local worker must cost no
   more than `parallel` does: no staging, no copies (as E13.3 does for xd).
3. **Never lose a result, never publish half of one.** Outputs go through the commit protocol, and the ledger
   records each tuple's state.
4. **Data movement is explicit or observed, never guessed silently.** A remote command sees its input files only
   because they were declared, inferred from the arguments with a visible rule, or found on a shared path the
   config names.
5. **One ledger, one coordinator.** Workers stay stateless, beyond their scratch.

## 3. Open questions for the owner

- **Front-end name.** Options are `xdis parallel`, with a short binary alongside, as `xd` is for `fd`. Candidates
  for the short name: `xp`, `xpar` or `xparallel`. Check package and PATH clashes first. This document writes
  `xp`.
- **Shell or argv by default.** GNU parallel runs each command through `$SHELL` and quotes replacement strings.
  xd uses argv only. Options:
  - shell by default, for compatibility, with `--no-shell`;
  - argv by default, with `--shell`.

  Recommendation: shell by default in `xp`, because parallel users write pipes and redirections. Keep argv in
  `xd` and `xdis run command`.
- **`{= perl expression =}`.** GNU parallel's Perl replacement strings cannot be supported faithfully without
  Perl. Options: refuse them with a clear message; support a fixed list of the common ones (`s/…/…/`, `uq()`);
  or embed a small expression language. Recommendation: refuse in v1, with the fixed list as a later story.
- **Licensing of compatibility tests.** The test suite runs the real GNU parallel to compare behaviour, so it
  needs GNU parallel installed. It does not copy its code or documentation.

---

## P1. Units without files (L)

**Goal:** the unit becomes an argument tuple. A file found by a scan is one kind of tuple.

- **P1.1: Tuple units in the ledger.** As the implementer, I want the ledger to hold units that are argument
  lists, so that any job can resume.
  *AC:*
  - A unit row holds the tuple, an ordered list of byte strings (arguments need not be UTF-8), its sequence
    number (`{#}`), and a hash of the tuple.
  - The run identity becomes: the command template, the input-source descriptors (P2), the hash of the
    materialized input list, the working directory, and the options that change results.
  - A rerun with the same identity resumes: tuples whose command succeeded are skipped.
  - Schema migration keeps v1 runs readable. File units become one-element tuples with their stat columns.
- **P1.2: Inputs recorded once.** As the operator, I want a run fed from stdin to resume even though stdin
  cannot be read twice.
  *AC:*
  - Inputs are read to the end, or up to `--max-inputs`, and stored in the ledger before the first task
    starts.
  - A rerun from the same terminal with no new stdin resumes from the stored list.
  - `--input-stream` (P10.3) starts tasks while input is still arriving. Its resume rule is stated: tuples are
    matched by content hash, not position.
- **P1.3: Pure-compute tasks.** As the operator, I want commands that read no files, such as `seq 1 1000 | xp
  ./simulate --seed {}`, to run anywhere with nothing transferred.
  *AC:* a tuple with no data movement (P4) runs on any worker with free slots. Its stdout and stderr are its
  result.
- **P1.4: Tuple limits.** *AC:*
  - A single argument longer than the worker's `ARG_MAX` fails the tuple as deterministic, with a clear
    message.
  - A run of 10 million tuples plans in bounded memory: the ledger is paged, and the scheduler holds only the
    open window.

## P2. Input sources like GNU parallel (M)

- **P2.1: `:::` and `::::`.** As the operator, I want parallel's input syntax.
  *AC:*
  - `xp cmd ::: a b c` gives three tuples.
  - `:::: file` reads one argument per line; `-` means stdin.
  - Several sources make the cross product, in parallel's order.
  - `:::+` and `::::+` link a source to the one before it, element by element.
  - With no source, input comes from stdin, one argument per line.
- **P2.2: Separators and grouping.** *AC:*
  - `-0` or `--null` splits on NUL; `-d` sets the delimiter.
  - `--colsep REGEX` splits each line into columns: `{1}`, `{2}` and so on.
  - `-N n` takes n arguments per command.
  - `-n` and `-m`/`-X` follow parallel's meaning for multiple arguments.
  - `--header :` names columns from the first line, as `{name}`.
- **P2.3: Ordering and selection.** *AC:*
  - `--shuf` randomizes the order, with the seed stored in the ledger so a resume keeps the order.
  - `--skip-first-line`, `--trim` and `--max-args` match parallel.
- **P2.4: Files found by fd or by a scan.** *AC:*
  - `xp … :::: <(fd …)` works as with parallel.
  - The existing scan (`xdis run command`) becomes an input source too: `--find ROOT --match '*.mkv'`. With it,
    a tuple keeps its stat columns, so the classify cache and source rechecks still apply.

## P3. Replacement strings and the command (M)

- **P3.1: The full common set.** *AC:*
  - `{}`, `{.}`, `{/}`, `{//}`, `{/.}`;
  - `{#}` (the sequence number), `{%}` (the slot number, unique among running tasks on its host);
  - `{n}` and `{n.}` and the rest for column or position `n`;
  - `{} ` used several times; `-I` to rename `{}`.
  - Expansion is tested against the real parallel for 200 generated inputs, as E13.2 tests fd.
- **P3.2: Shell mode.** *AC:*
  - In shell mode, each command runs as `sh -c` on the worker. Replacement strings are shell-quoted exactly as
    parallel quotes them.
  - `-q` turns quoting off.
  - `--shellquote` prints the quoted form.
  - The worker's shell is part of the fingerprint (E8). A `bash` command on one host and `dash` on another
    prompts.
- **P3.3: Slot-aware commands.** As the operator, I want `{%}` to let commands pick a GPU or a port.
  *AC:*
  - Slots are numbered per host, from 1.
  - `CUDA_VISIBLE_DEVICES={%}` works.
  - `--slot-env NAME` exports the slot number as an environment variable.
- **P3.4: Templates in a job file.** *AC:* the E9 TOML job file gains `inputs` (sources as in P2), `shell = true`
  and `results` (P5.3), so a long command line can be saved and rerun.

## P4. Data movement (L)

This is the largest gap. GNU parallel moves files over ssh only when told (`--transferfile`, `--return`,
`--cleanup`, `--basefile`). xdis can do better, but it must stay predictable.

- **P4.1: Declared transfers.** As the operator, I want parallel's transfer options.
  *AC:*
  - `--transferfile ARG` (or `--tf`) pushes the named file into the task's mirror directory before the command
    runs. ARG may use replacement strings, such as `--tf {}`.
  - `--return FILE` pulls a result back and publishes it through E6; it is repeatable.
  - `--cleanup` removes the task's mirror after the pull. It is always on for xdis; the flag is accepted and
    ignored.
  - `--trc FILE` means all three.
- **P4.2: Observed outputs.** *AC:*
  - `--collect new|changed|all` (as E13.4) finds the files the command created or changed in its mirror and
    publishes them, so `--return` lists are not needed.
  - A new file goes in only if nothing exists at that path (no replace).
  - A changed file replaces its original only if the original has not changed since the push.
- **P4.3: Inferred inputs.** *AC:*
  - `--infer-inputs` treats every argument that names an existing file under the working directory as an
    input, and pushes it.
  - `--dry-run` lists, per tuple, the inferred files and the host.
  - Arguments that name directories push the whole directory only with `--infer-dirs`.
- **P4.4: Base files, pushed once per host.** As the operator, I want a model file or a lookup table sent to each
  worker once, not once per task.
  *AC:*
  - `--basefile FILE` (or `--bf`) is pushed once per worker per run, into a content-addressed cache in scratch
    (keyed by xxh3-128). Tasks see it at the same relative path.
  - A file already in the cache from an earlier run is not sent again.
  - The cache is bounded by size, and evicts least recently used.
- **P4.5: Shared paths.** As the operator, I want no copying when every host mounts the same storage.
  *AC:*
  - The config maps shared roots per worker: `shared = { "/mnt/raid6" = "/mnt/raid6" }`, or a different mount
    point.
  - A task whose inputs and outputs all sit under a shared root runs in place, with paths rewritten.
  - Publishing still goes through intents, with the rename done on the worker's view, and the coordinator
    verifies the result.
  - `xdis doctor` checks each mapping by writing a probe file from the coordinator and reading it on the worker.
- **P4.6: Choosing the host by data.** *AC:*
  - A tuple whose inputs total more than `--local-above SIZE` runs only on the local worker. Moving it would cost
    more than encoding it.
  - With shared roots, the scheduler prefers the host with the data.
- **P4.7: Large inputs streamed.** *AC:* inputs over 1 GB start being pushed while earlier tasks still run, under
  the scratch limits of E9.2. A task whose inputs cannot fit on any worker fails as capability, with the size in
  the message.

## P5. Output like GNU parallel (M)

- **P5.1: Grouping modes.** *AC:*
  - `--group` (default): a command's output comes as one block when it ends.
  - `--line-buffer`: whole lines, as they arrive, interleaved between commands.
  - `--ungroup` (`-u`): bytes as they arrive.
  - Output crosses the worker channel in frames, with backpressure. A command that writes faster than the
    coordinator prints is paused, and its output is never dropped.
- **P5.2: Ordering and tags.** *AC:*
  - `--keep-order` (`-k`) prints blocks in input order, holding later ones in a spool file that the ledger
    tracks. A resume prints the remaining blocks in order.
  - `--tag` prefixes each line with the arguments; `--tagstring STR` sets the prefix.
- **P5.3: `--results DIR`.** *AC:*
  - Each tuple's stdout, stderr and exit status go to files under DIR, laid out as parallel lays them out (by
    source and value).
  - A CSV or TSV joblog of the results (`--results out.tsv`) matches parallel's columns.
- **P5.4: Large outputs.** *AC:* stdout or stderr over 64 MiB is spooled to worker scratch and pulled as a file,
  instead of passing through the control channel.

## P6. Scheduling for mixed work (L)

- **P6.1: Weighted slots.** As the operator, I want a task that uses 8 threads to count as 8 slots.
  *AC:*
  - `--cpus-per-task N` (or `cpus = N` in a job file) reserves N slots per task.
  - A worker never runs more than its slots' worth.
  - The live view shows tasks and slots separately.
- **P6.2: Resource limits like parallel's.** *AC:*
  - `--load MAX` starts no task on a host whose load average exceeds MAX.
  - `--memfree SIZE` starts none while free memory is below SIZE; `--memsuspend SIZE` suspends tasks with SIGSTOP
    as parallel does.
  - `--delay SECS` spaces starts.
  - `--nice N` runs commands at that niceness.
  - All are per host, from the worker's own statistics (it already sends them each second).
- **P6.3: Capability tags.** *AC:*
  - Workers carry tags in the config (`tags = ["gpu", "x86_64", "nvenc"]`) and detected ones (`arch`, `os`).
  - `--require gpu` runs tuples only where the tag is.
  - A tuple that no worker can run fails as capability, at plan time.
- **P6.4: Adaptive slots.** *AC:*
  - With `--slots auto`, the coordinator measures throughput per host, adding or removing a slot every few
    minutes, and keeps the setting that gives the most tasks per minute. It stays within `cores` and the
    memory limits.
  - The choice is stored per host and per command, so the next run starts from it.
- **P6.5: Fair to the desktop.** *AC:* the coordinator's `cores` limit (already built) applies to `xp` too.
  `--idle-only HOST` runs work on that host only while its interactive load is low.

## P7. Workers without setup (M)

- **P7.1: Ad hoc hosts.** As the operator, I want `-S apollo,4/mac` the way parallel takes `--sshlogin`, with no
  config file.
  *AC:*
  - `-S host`, `-S n/host` (n slots), `-S :` (the local machine) and `--sshloginfile FILE` work.
  - `--sshloginfile ..` reads `~/.parallel/sshloginfile`, as parallel does.
  - Hosts named this way get the same fingerprint check, deploy and host statistics as configured workers.
- **P7.2: Environments.** *AC:*
  - `--env NAME` copies variables to the worker. `--env _` copies everything that differs from a clean login
    shell, as `env_parallel` does.
  - `--workdir DIR` sets where commands run on the worker: `...` means a fresh directory per task, which is the
    default.
- **P7.3: Tools on demand.** *AC:*
  - `--require-tool ffmpeg` checks for the tool on each worker before work starts, and excludes hosts without
    it.
  - `--ship FILE` sends a script or a static binary with the run, as a base file that is executable.
- **P7.4: Containers.** *AC:* `--image IMAGE` runs each command in podman or docker on the worker. The image
  digest is part of the fingerprint, so every host runs the same bits.
- **P7.5: More platforms.** *AC:*
  - FreeBSD workers build and pass the worker tests.
  - Windows workers through WSL, with paths mapped, are a later stretch goal.

## P8. Reliability, parallel's way (M)

- **P8.1: Joblog.** *AC:* `--joblog FILE` writes parallel's columns (`Seq Host Starttime JobRuntime Send Receive
  Exitval Signal Command`), produced from the ledger. Tools that read parallel's joblog can read it.
- **P8.2: Resume flags.** *AC:*
  - `--resume` and `--resume-failed` (or `--retry-failed`) behave as in parallel.
  - They are aliases of the ledger's own resume: the joblog is not needed for them to work.
- **P8.3: Retries and halting.** *AC:*
  - `--retries N` retries a failed command up to N times, on a different host when there is one.
  - `--halt now,fail=1`, `--halt soon,fail=10%` and `--halt now,success=1` follow parallel.
  - `now` aborts like a second Ctrl-C; `soon` drains like the first.
- **P8.4: Timeouts.** *AC:* `--timeout SECS` and `--timeout 200%` (relative to the median runtime so far) cancel a
  command and retry it as transient.
- **P8.5: Exit status.** *AC:* parallel's rule applies: the number of failed commands, capped at 101, then 255 for
  other errors. In shell mode a command killed by a signal counts as failed.

## P9. Pipe mode (L)

- **P9.1: `--pipe`.** As the operator, I want a big stream split into blocks and processed across hosts.
  *AC:*
  - `cat big.log | xp --pipe --block 64M grep ERROR` cuts stdin at record boundaries (`--recend`, default
    newline; `--recstart`) into blocks.
  - Each block is a task whose stdin is that block. Blocks go to workers through the transport, not the control
    channel.
- **P9.2: `--pipepart`.** *AC:* `xp --pipepart -a big.csv --block 256M …` cuts a file by byte ranges, adjusted to
  record boundaries, without reading it through stdin. On shared paths (P4.5), workers read their own range in
  place.
- **P9.3: Ordered output.** *AC:* with `-k`, block outputs are printed in block order, as P5.2 does.
- **P9.4: Map and reduce.** *AC:* `--reduce CMD` runs CMD on the coordinator over the outputs in order, so
  `xp --pipe wc -l --reduce 'awk "{s+=\$1} END {print s}"'` works. This is a small story once P9.1 and P5.2 exist.

## P10. Queues and long-lived work (L)

plan.md §9 lists the open questions. This epic answers them for `xp`.

- **P10.1: A coordinator that stays up.** *AC:*
  - `xdis serve` runs the coordinator as a user service (a systemd unit is included). It holds the workers'
    sessions open.
  - `xp --submit …` adds a run to it and returns at once. `xdis ctl ls | drain | cancel | logs RUN` manage runs.
- **P10.2: Sharing the machines.** *AC:*
  - Runs have priorities and weights.
  - Free slots go to the run with the lowest share of its weight.
  - A higher priority run takes slots as tasks finish, without killing any.
- **P10.3: Growing input.** *AC:* `tail -f queue.txt | xp --input-stream cmd` starts each line as it arrives,
  with `--line-buffer` output. The run stays open until stdin closes.
- **P10.4: A semaphore, like `sem`.** *AC:* `xp --semaphore --id name -j4 cmd` queues one command into a named run
  of the service, so shell scripts can use the cluster one command at a time.

## P11. Seeing what happens (M)

- **P11.1: The live view for any job.** *AC:*
  - The open-units box shows commands (shortened argv) and their host, elapsed time and output size.
  - The log box shows failures with their exit status.
  - `--bar`, `--eta` and `--progress` print parallel-style progress on stderr when the full-screen view is off.
- **P11.2: Per-command statistics.** *AC:* runtimes per host and percentiles go into the ledger. `xdis status`
  shows them, and P6.4 and P8.4 use them.
- **P11.3: Metrics.** *AC:* `xdis serve` exposes per-host and per-run counters in Prometheus format on a local
  socket. This is off by default.

## P12. Compatibility suite (M)

- **P12.1: Equivalence tests against GNU parallel.** *AC:*
  - A suite runs about 200 command lines through `parallel` and through `xp` with a `localhost` ssh worker (as
    E13.9 does with fd).
  - It compares the output (as a multiset, or in order with `-k`), the exit status, joblog columns other than
    times and hosts, and the files created.
  - The suite skips cases that need features listed as unsupported.
- **P12.2: Compatibility table.** *AC:*
  - Generated from the suite: every parallel option, supported, partly supported (with how) or not supported
    (with why).
  - Published in the README.

## P13. Safety (S–M)

- **P13.1: No surprise shells.** *AC:* in argv mode, nothing is ever interpreted by a shell. In shell mode,
  quoting is tested with hostile inputs: `$(…)`, backticks, quotes, newlines, leading dashes and non-UTF-8 bytes.
- **P13.2: Containment.** *AC:* `--sandbox` runs commands with bubblewrap on Linux workers: only the task's
  mirror is writable, and the network is optional. Off by default.
- **P13.3: Secrets.** *AC:* variables passed with `--env-secret NAME` go to workers over the ssh channel only.
  They never reach the ledger, the run log or the joblog.

---

## 4. Suggested order

1. **P1 and P2:** units without files, and the input sources. With P3.1 and argv mode, this already gives a
   useful distributed `xargs`.
2. **P3.2 (shell mode), P5.1 and P5.2 (output), P8 (reliability):** this is where most parallel command lines
   start to work unchanged.
3. **P4.1 to P4.4 (transfers and base files), P7.1 (ad hoc hosts):** remote work without a config file.
4. **P12:** the compatibility suite, grown alongside the steps above from step 2 onwards.
5. **P6 (weighted slots and resources):** needed before ffmpeg chunk jobs share hosts with other work.
6. **P9 (pipe mode), P4.5 (shared paths), P10 (service and queues), P11, P13.**

## 5. Not planned

- Perl replacement strings beyond the fixed list (see open questions).
- GNU parallel's `--sqlmaster` and `--sqlworker`: the ledger and the service (P10) cover the need.
- `--tmux` and `--fifo`. `--fifo` can come later on top of P9 if wanted.
- Running without ssh: there is no listening daemon on workers, and none is planned.
