# The Windows box as a third worker, through WSL

A plan for adding the 16-core Windows machine downstairs as an xdis worker, so that `xdis run comics-avif`
(the job that replaces czbtoavif, plan.md E2) can use it beside this box and apollo. The work is mostly setup
on the Windows side, plus a few checks in xdis. It follows how apollo was set up (`docs/hosts.md`).

The story format is the one in plan.md §5: *As the operator, I want …, so that …*, with binding acceptance
criteria (AC). *Manual* means checked by hand and written down in `docs/hosts.md`.

## 1. Context

### What we know

- The machine is `Yoges@192.168.50.166`. Set up on 2026-12-08: see the *As built* notes below and
  `docs/hosts.md`.
- **The user's limit: never more than half its CPU.** Someone uses the machine: there is a console login and
  a tmux session in its Ubuntu distro.
- The worker is named `windows`, which is also its `~/.ssh/config` alias on this box.
- Today's run uses this box (8 physical cores for xdis, 14 slots) and apollo (24 slots), over a 10G link.
  At 24 slots, apollo needed about 8-10 MiB/s pushed to it, 3-4 MiB/s pulled from it, and about 13 GiB of
  memory.

### How it fits

- The coordinator stays on this box, which owns the data (`tank`). The Windows box is an **ssh worker**,
  like apollo: pages are pushed to its scratch with xs-rs, encoded there, and pulled back.
- xdis runs inside **WSL2**: a real Linux kernel, so the worker is an ordinary `Linux x86_64` host.
  - The coordinator deploys its own binary to it, since the platform matches this box's (`remote.rs`).
  - avifenc, avifdec, magick and xs-rs are the same Linux builds as on the other hosts.
- **Rejected:** running czbtoavif by itself in WSL, on the library mounted over SMB or NFS.
  - Every page would then cross the network twice, with nothing to share the work with the other two
    machines.
  - It would have no ledger, failure record or resume, and it would need its own lock on the library.
- **Rejected:** native Windows builds of avifenc and xdis. xdis's worker depends on Unix process groups,
  signals and `/proc`, and Windows builds of libavif would never match the others' output bytes.

### What can go wrong, and where it is handled

| Risk | Story |
|---|---|
| Output bytes differ from this box's (apollo's Arch libavif did, on 2 of 770 pages) | W2 |
| WSL2 sits behind NAT, so it can't be reached from the LAN | W3 |
| WSL, or Windows itself, stops, sleeps or reboots for updates in the middle of a run | W4 |
| The VM gets only half the RAM by default, and scratch on `/mnt/c` is slow | W1, W5 |
| The machine is also used for other things downstairs | W6 |
| No temperatures or real CPU clock inside a VM | W5.4 |

## 2. Epics and user stories

### W0: Know the machine

- **W0.1: Record the hardware and Windows.** As the operator, I want the machine's facts written down, so
  that later choices (the libavif build, slots, memory) are based on them.
  *AC (manual):* `docs/hosts.md` gets a section for `windows` that records:
  - The CPU model, and whether it has AVX-512 (Ryzen 7000/9000: yes; recent Intel desktop chips: no).
    W2.2 depends on this.
  - Cores and threads, RAM, the drive the distro will live on, and its free space.
  - The Windows edition and build (`winver`). Mirrored networking (W3.1) needs Windows 11 22H2 or later.
  - The link to this box: wired or Wi-Fi, its speed, and the address and subnet.

  *As built:*
  - CPU: a Ryzen 9 7950X, the same as this box: 16 cores, 32 threads, with AVX-512.
  - 31 GiB of RAM, and 1.1 TB free on C:.
  - Windows 11 Pro build 26300, an Insider build.
  - Wi-Fi only: Wi-Fi 6E at a 216 Mbps link. This box is on Wi-Fi for that subnet too (`wlan0`,
    192.168.50.4).
- **W0.2: Name the worker.** As the operator, I want one name for the box everywhere (the ssh alias, the
  worker name in `xdis.toml`, the view's panel title).
  *AC:* the name is in `docs/hosts.md` and is used throughout this file.
  *As built:* `windows`.

### W1: WSL2 and the distro

- **W1.1: Install WSL2 with Arch Linux.** As the operator, I want the same distribution family as apollo, so
  that the package-level fixes in `docs/hosts.md` work unchanged.
  *AC (manual), in an administrator PowerShell:*
  ```powershell
  wsl --install --no-distribution
  wsl --update
  wsl --install archlinux
  ```
  - `wsl -l -v` shows `archlinux` at version 2.
  - A user named like the one on this box, with sudo.
  - If C: is small, the distro is moved to a larger fast drive (`wsl --manage archlinux --move <dir>`).

  *As built:* WSL 3.0.5 was already installed, with `Ubuntu` (the default, in use) and `archlinux` (stopped).
  xdis uses `archlinux`, and Ubuntu is left alone.
- **W1.2: systemd in the distro.** As the operator, I want sshd to run as a service and start on its own.
  *AC:* `/etc/wsl.conf` has the following, and after `wsl --shutdown` and a restart,
  `systemctl is-system-running` reports `running` (or `degraded`, with the failing units explained).
  *As built:* already set in both distros, and nothing needed restarting.
  ```ini
  [boot]
  systemd=true
  ```
- **W1.3: Give the VM the machine.** As the operator, I want WSL to see every core and enough memory.
  *AC:* `%UserProfile%\.wslconfig` is set as below, and inside WSL `nproc` prints the machine's thread count
  and `free -g` the memory set here. Memory is about 0.6 GiB per slot plus 4 GiB, checked in W6.1.
  *As built:* **not done.** A `.wslconfig` change takes effect only after `wsl --shutdown`, which would end
  the Ubuntu session in use, and it would cap Ubuntu as well. W6.2's cgroup limit takes its place. The VM
  keeps its defaults: 32 vCPUs and 15 GiB, shared with Ubuntu. Not needed with the route in W3:
  `networkingMode` and `vmIdleTimeout`.
  ```ini
  [wsl2]
  processors=32            # every thread; lowered in W6.2 if the machine is shared
  memory=24GB
  swap=8GB
  networkingMode=mirrored  # W3.1
  vmIdleTimeout=-1         # W4.1
  [experimental]
  sparseVhd=true           # scratch churn doesn't grow the disk image for good
  ```

### W2: Byte-identical output

The run's baseline is this box. A worker whose calibration hashes differ needs `--accept-mismatch`, and
apollo showed that a "same version" libavif from another build can change some pages (`docs/hosts.md`).

- **W2.1: Same tool versions as this box.** As the operator, I want libavif, aom, ImageMagick and
  ghostscript at this box's versions.
  *AC:* installed from the Arch Linux Archive snapshot that matches this box, as was done for apollo.
  `avifenc --version`, `avifdec --version` and `magick -version` print the same versions as here, and
  `/usr/share/ghostscript/iccprofiles/srgb.icc` exists with the same xxh3.
  *As built:* matched to apollo rather than to this box, because that combination is the one proven
  identical. The distro was fully upgraded to apollo's Arch Linux Archive snapshot (2026-10-22), which is
  now pinned in its mirrorlist: aom 3.15.2, ImageMagick 7.1.2-34, ghostscript 10.08.0, dav1d 1.5.4, and the
  same glibc. The profile's hash matches.
- **W2.2: Same libavif build.** As the operator, I want this box's CachyOS libavif, which is what made apollo
  byte-identical.
  *AC:*
  - With AVX-512: this box's `libavif-…-x86_64_v4` package, its signature checked here with
    `pacman-key --verify`, installed in WSL with `pacman -U --arch x86_64_v4`.
  - Without AVX-512: the `x86_64_v3` build of the same version from CachyOS's v3 repository. Its calibration
    hashes are compared with this box's before anything else is tried.
  - Every library it links is present (`ldd /usr/lib/libavif.so | grep 'not found'` prints nothing).
  *As built:* the AVX-512 case: this box's `libavif-1.4.2-1.1-x86_64_v4`, its signature checked here.
- **W2.3: Prove it.** As the operator, I want proof that the box's output matches this box's, not only the
  calibration set.
  *AC:*
  - `xdis doctor` shows `windows` with no calibration difference. The kernel (`…microsoft-standard-WSL2`) and
    CPU model may differ: those are info-only (E8.2).
  - The rehearsal used for apollo (770 real pages, output bytes compared page by page) shows 0 differences.
  - If either fails and W2.2's builds can't fix it, the decision is recorded in `docs/hosts.md`: accept the
    differences with their count, or keep `windows` out of byte-identical runs.

  *As built:* `xdis doctor` gives fingerprint `f0e070c5f0066365`. All four calibration hashes match this
  box's. The only differences are version strings (dav1d, aom, ImageMagick), the kernel and the OS, the
  same as with apollo. The rehearsal set (the 5 archives, 770 pages) was encoded once with this box alone
  and once with `windows` alone, to separate output folders with their own ledgers: **all 770 AVIF pages
  are byte-identical.**
- **W2.4: Keep it identical.** As the operator, I want an update not to change libavif quietly.
  *AC:* `pacman.conf` in WSL has `IgnorePkg = libavif aom imagemagick ghostscript`. `docs/hosts.md` says, as for
  apollo, that a `pacman -Syu` must not replace them during a run. E8.5 would notice a change anyway and drain
  the worker.
  *As built:* done, and the mirrorlist stays pinned to the snapshot as well.

### W3: Reachable over ssh

- **W3.1: WSL on the LAN.** As the operator, I want the distro reachable at the Windows machine's own address,
  so that no port forwarding breaks when WSL's internal address changes.
  *AC:*
  - `networkingMode=mirrored` (W1.3). Inside WSL, `ip addr` shows the LAN address.
  - On Windows 10, or a build without mirrored mode: NAT with `netsh interface portproxy` to the distro's
    address, refreshed by the startup task in W4.1. Recorded as the fallback, not the plan.
- **W3.2: sshd in WSL, keys only.** As the operator, I want the coordinator's headless ssh (E4.2:
  `BatchMode`, `StrictHostKeyChecking yes`) to work without prompts.
  *AC:*
  - `openssh` is installed and `sshd` is enabled with systemd.
  - It listens on port **2222**, so it never collides with a Windows OpenSSH server on 22.
  - `PasswordAuthentication no`. This box's public key is in `~/.ssh/authorized_keys`.
- **W3.3: Through both firewalls.** As the operator, I want inbound 2222 allowed only where it is needed.
  *AC, in an administrator PowerShell:* mirrored mode filters inbound traffic with the Hyper-V firewall.
  ```powershell
  New-NetFirewallHyperVRule -Name xdis-ssh -DisplayName "xdis: ssh into WSL" -Direction Inbound `
      -VMCreatorId '{40E0AC32-46A5-438A-A0B2-2B479E8F2E90}' -Protocol TCP -LocalPorts 2222
  ```
  - A Windows Defender Firewall rule also allows TCP 2222, from the LAN subnet only.
- *As built, in place of W3.1 to W3.3:* none of them was needed, and W3.1 would have needed a WSL restart.
  - The Windows OpenSSH server was already running, with `DefaultShell` set to `bash.exe`.
  - Arch's sshd runs on **2223** inside WSL, keys only. 2222 is Ubuntu's sshd.
  - The alias's `ProxyCommand` is `scripts/wsl-proxy.sh Yoges@192.168.50.166 archlinux 2223`.
    - It logs in to Windows and runs `wsl.exe` to start the distro and its sshd (WSL starts on demand),
      and reads the distro's address on WSL's NAT switch.
    - Then it connects with `ssh -W <address>:2223` through the same Windows server.
  - There is no port forward, firewall rule, or address to keep up to date, and xdis's control master
    (E4.2) multiplexes over that one connection.
  - **Two routes failed.** Both go through WSL's Windows-to-Linux relay.
    - `wsl.exe … /usr/sbin/sshd -i` over a pipe: a closed connection never reached the distro, so after a
      lost heartbeat the old worker lived on, and every reconnect was refused ("another worker is serving
      run …").
    - `ssh -W 127.0.0.1:2223`, through WSL's localhost forwarding: it stalls for good when data flows both
      ways at once. 60 MB each way got stuck after 49 MB, so heartbeats stopped after about 30 s of
      encoding.
    - The distro's own address has neither problem: 60 MB each way takes 15-17 s, the same as a plain
      Windows login. A dead link ends the remote session.
- **W3.4: An alias on this box.** As the operator, I want `ssh windows` to just work.
  *AC:*
  - `~/.ssh/config` here has `Host windows` with `HostName`, `Port 2222` and `User`.
  - The host key is in `known_hosts`, checked against `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`
    run in WSL.
  - `ssh -o BatchMode=yes windows true` succeeds in under 1 s.

  *As built:*
  - `Host windows` with `HostName windows-archlinux` and the `ProxyCommand` above (port 2223).
  - The host key was read over the Windows login, which is already trusted, and saved as
    `windows-archlinux`.
  - A login takes 0.7 s, or 3.1 s when the distro was stopped.

### W4: Always available

- **W4.1: WSL runs without anyone logged in.** As the operator, I want the worker up after Windows starts,
  with no login and no terminal window open.
  *AC (manual):*
  - A Task Scheduler task runs at startup, "whether the user is logged on or not", as the WSL user:
    `wsl.exe -d archlinux --exec /bin/sleep infinity`. It keeps the distro, and so systemd and sshd,
    running.
  - With `vmIdleTimeout=-1`, the VM isn't stopped when idle.
  - Test: reboot Windows, don't log in, and `ssh windows uptime` works within 3 minutes.

  *As built:* there is no task. The Windows OpenSSH service starts WSL and the distro on demand, for any
  login, so a desktop login isn't needed. `vmIdleTimeout` is not set either: an idle VM may stop, and the
  next connection starts it again.
  - Tested with `wsl --terminate archlinux`: the next `ssh windows` started it, in 3.1 s.
  - WSL stops a distro about 15 s after its last `wsl.exe` process ends, and open ssh connections don't
    count: a connection was cut after 18 s.
  - So `wsl-proxy.sh` holds a `wsl.exe` process for as long as connections last: `xdis-wsl-keeper` in the
    distro starts sshd, prints the address, and stays while any connection to port 2223 is open. It ends
    by itself 15-45 s after the last one, so it can't leak even if Windows never passes a close on.
  - With it, a connection lasted 6 minutes, and nothing was left afterwards.

  **Not yet tested:** a Windows reboot, because the machine is in use.
- **W4.2: Windows doesn't sleep or reboot under a run.** As the operator, I want Windows' own power and update
  behaviour not to cut a run short.
  *AC (manual):*
  - The power plan never sleeps or hibernates while plugged in (`powercfg /change standby-timeout-ac 0`,
    `hibernate-timeout-ac 0`).
  - Windows Update's active hours cover the usual run times.
  - `docs/hosts.md` notes that Windows may still reboot for updates outside active hours: W4.3 covers it.

  *As built:* nothing to change. Sleep and hibernation were already off on AC and DC, the plan is "High
  performance", and the active hours are 09:00-02:00. As an Insider build, it may get updates more often.
- **W4.3: A reboot in the middle of a run costs only its tasks.** As the operator, I want the run to carry on
  without `windows` and take it back when it returns, as E5.4 does for apollo.
  *AC (manual):*
  - During a run, `wsl --shutdown` on Windows, then a full Windows restart.
  - Each time, `windows`'s leased tasks go back to the queue at once, and the other two workers keep encoding.
  - `windows` is reconnected without a restart of the run, after it passes the fingerprint check again.
  - No unit is committed twice or lost (`xdis status`).

  *Not yet tested:* both steps would disrupt whoever is using the machine. Do this when it's free.
- **W4.4 (optional): Wake it from here.** As the operator, I want to start a run without walking downstairs.
  *AC:*
  - Wake-on-LAN is enabled in the firmware and on the network adapter.
  - `wol <mac>` from this box brings `ssh windows` up within 3 minutes.
  - Whether xdis should send it itself, at the start of a run, is a separate decision. Not part of this plan.

### W5: The xdis worker

- **W5.1: xs-rs.** As the operator, I want the pinned xs-rs build there, as on apollo.
  *AC:*
  - `~/.local/bin/xs-rs` is copied from this box, not installed with `xs-rs --install`, which fetches the
    0.1.0 release.
  - `ssh windows '~/.local/bin/xs-rs --version'` prints the same commit as here.

  *As built:* `f8759509e268`, the same as here and on apollo.
- **W5.2: Scratch on the distro's own disk.** As the operator, I want pages and results on ext4 inside the
  VM, never on `/mnt/c`, where every file goes through the much slower 9P bridge.
  *AC:*
  - `scratch = "~/.cache/xdis"`, inside the distro.
  - `docs/hosts.md` records the free space on the drive that holds the disk image. With the queue on ssh
    workers (619c6fc), it needs room for the queued tasks: a few GiB at most.

  *As built:* the distro's disk (`/dev/sdd`) has 954 GiB free, and C: has 1.1 TB.
- **W5.3: The config entry.** As the operator, I want `windows` in `~/.config/xdis/xdis.toml`, and in
  `docs/xdis.example.toml` as an example.
  *AC:* `xdis doctor` connects, deploys xdis, shows the fingerprint (W2.3) and round-trips 64 KiB over xs-rs.
  ```toml
  [[worker]]
  name = "windows"
  kind = "ssh"
  host = "windows"            # the ~/.ssh/config alias (ProxyCommand: scripts/wsl-proxy.sh)
  slots = 22                  # about 80% of the machine, overhead counted: W6.2
  scratch = "~/.cache/xdis"
  xs_rs_path = "~/.local/bin/xs-rs"
  ```
- **W5.4: The live view inside a VM.** As the operator, I want `windows`'s panel to be honest about what a VM
  can see.
  *AC:*
  - WSL has no `hwmon` or thermal zones. The panel then shows no temperature, rather than a wrong one or a
    blank gap. A test feeds `host.rs` a `/sys` with no sensors.
  - The CPU clock shown is whatever `/proc/cpuinfo` reports. If that is a constant base clock in WSL, the
    panel leaves it out.
  - Real temperatures would need a reader on the Windows side. Not part of this plan.

  *As built:*
  - WSL has no `hwmon` devices or thermal zones, and the view already draws temperatures only when a
    host reports some.
  - `/proc/cpuinfo` gives a constant 4,491 MHz, which the panel still shows. Leaving it out is still open,
    as is the test with a sensorless `/sys`.
  - The per-CPU meters show all 32 vCPUs, although the slice (W6.2) uses only half of them in total.

### W6: Capacity and sharing the machine

- **W6.1: Size the slots.** As the operator, I want slots and memory set from measurements, not guesses.
  *AC:*
  - Run with slots equal to the thread count, then measure memory at peak (`free`) and encoder count (as in
    plan.md's 4-minute samples).
  - Set `slots`, and `.wslconfig`'s `memory`, so that the peak stays under the limit, with WSL's swap
    unused.
  - Record the pages per minute next to apollo's figure in plan.md.

  *As built:* the user's limit decided the slots (W6.2), not memory. At 15 encoders, the slice peaked at
  2.1 GiB, far below its 10 GiB `MemoryHigh`. The rehearsal set took about 75 s at 12 slots: its pages are
  smaller than Dekai's, so its pages-per-minute figures aren't comparable with apollo's. The first Dekai
  minutes will give that figure.
- **W6.2: Leave the machine usable.** As the operator, I want to choose how much of the box a run takes, in
  case someone is using it.
  *AC:*
  - `docs/hosts.md` gives two settings: all threads, and a shared setting (for example 24 slots, with
    `processors=24`).
  - The shared setting leaves the Windows desktop responsive while encoding (manual).

  *As built (the user's limit: "Dont use more than half its CPU"):*
  - The cap is a systemd limit in the `archlinux` distro, not `.wslconfig` (see W1.3):
    `/etc/systemd/system/user-1000.slice.d/50-xdis.conf` sets `CPUQuota=1200%`, `MemoryHigh=10G` and
    `MemoryMax=12G`.
  - Every process of the `sanjee` user there is in that slice, ssh sessions included: checked in
    `/proc/self/cgroup`. Ubuntu, and anything else on the machine, is not limited.
  - Why 12 and not 16: Windows spends CPU outside the VM, running it and relaying and encrypting its
    traffic a second time. So each encoder costs about 3.4% of the machine, where one thread is 3.1%.
    Windows' own total CPU with every slot encoding (2 s samples, including about 6% of its own use):
    - 15 encoding at a 16-thread cap: average 42.5%, peak 58%.
    - 14 at 14 threads: average 49.8%, peak 52%.
    - 12 at 12 threads: average 43.2%, **peak 44.8%**. This is the setting kept.
  - `nproc` inside the slice honours the quota and prints 12. The config sets 12 slots explicitly.
  - **Raised to about 80% on 2026-12-08** (the user: "have this use about 80% cpu for the windows
    machine"): `CPUQuota=2200%` and 22 slots. With all 22 encoding, Windows' total was 75-79% (average
    76.6%), and the slice's memory peaked at 3.6 GiB.
- **W6.3: The network is not the limit.** As the operator, I want proof that the link keeps `windows` fed.
  *AC:*
  - Over the link recorded in W0.1, `windows`'s push and pull rates during a run stay below half the link's
    measured capacity (`iperf3` from this box).
  - With 30 slots, expect about 12 MiB/s pushed to it and 5 MiB/s pulled from it: a wired 1 GbE link has
    room, while Wi-Fi might not.

  *As built:* both ends are on Wi-Fi. 100 MB took 6.5-7.4 s one way (about 14 MB/s), and 60 MB each way at
  once took 15-17 s. The rehearsal at 12 slots moved 304 MiB out and 187 MiB back in about 75 s, roughly
  4 MiB/s and 2.5 MiB/s. That is well under the link, but it's Wi-Fi, so W7.1 should watch it during a real
  run.

### W7: Into production

- **W7.1: Three hosts in one run.** As the operator, I want all three machines kept busy, with no one of them
  starved by the others.
  *AC:*
  - A run with `this box + apollo + windows`, sampled every 3 s for 4 minutes as in plan.md step 10, keeps each
    host at or above 90% of its slots.
  - Remote-first dispatch and the per-worker queue (619c6fc) share work between two ssh workers by their
    slots. If not, that is a bug to fix in xdis, with a test.
- **W7.2: Join the Dekai run.** As the operator, I want `windows` to take part in the run that is already going.
  *AC:*
  - The run is restarted at the user's request, with one more `--accept-mismatch` (from `xdis doctor`) if W2.3
    left an accepted difference.
  - It resumes the same run: "N files failed before and are left alone", and nothing is re-encoded.
- **W7.3: Write it down.** As the operator, I want the setup reproducible.
  *AC:*
  - `docs/hosts.md` has `windows`'s full setup and checks, as for apollo.
  - plan.md's step notes record what W2, W6 and W7 measured.
  - The README's machine list includes it.

  *As built (2026-12-08, the user: "Add it to the run"):*
  - `windows` is in the live config (`~/.config/xdo/xdo.toml`; a backup is beside it), with 22 slots.
  - The Dekai run was drained (one Ctrl-C, 28 s) and resumed on the same build (573237a), with
    `--accept-mismatch f0e070c5f0066365` added beside the other two IDs. It reported "202 files failed
    before and are left alone", and `windows` connected with 22 slots.
  - W7.1, sampled every 3 s for 2 minutes:
    - This box averaged 24.5 encoders (at least 20) and apollo 22.4 (at least 18).
    - `windows` was full (19-22) apart from one 30 s gap, down to 0-11. Several samples are missing
      where the sampler's 5 s ssh timeout ran out.
    - The live view showed `windows` at 22/22 and 893 pages a minute, with 6.6 MiB/s pushed and 3.5 MiB/s
      pulled over the Wi-Fi.
    - Whether the gaps come from the Wi-Fi or from planning is still to be seen over a longer stretch.
  - The README is not updated yet.

## 3. Order and what blocks what

1. W0, then W1 and W3. After W3, `ssh windows` works.
2. W2. Nothing joins a byte-identical run before W2.3 passes or its difference is accepted.
3. W5, then W4. W4.3 needs a working worker to test.
4. W6, then W7.

Only W5.4 (no sensors in the view) and anything W7.1 finds need changes in xdis. Everything else is setup
and documentation.

## 4. Open questions for the user

Answered on 2026-12-08 by looking at the machine:
- The CPU is a Ryzen 9 7950X with AVX-512, with 31 GiB and Windows 11 build 26300.
- It's on Wi-Fi only, as is this box for that subnet.
- It is used while runs go, so the user set the limit at half its CPU.

Still open:
- May it reboot for updates overnight? It's an Insider build, and W4.3 hasn't been tested yet.
- Should `windows` join the Dekai run (W7.2)?
