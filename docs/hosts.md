# Hosts

What each machine needs before xdis can use it (plan.md E0.2 and E0.3). Once a worker is in the config,
`xdis doctor` checks it: it connects, compares fingerprints against the first worker, and round-trips 64 KiB
over xs-rs. The manual checks below come first, for a worker that is not set up yet.

## Coordinator: this box

CachyOS on a Ryzen 9 7950X (32 threads). It owns the data (`tank` at `/mnt/raid6`).

- Already present: `avifenc`, `avifdec`, `magick`, `fd`, `cargo`.
- **xs-rs:** the copy in `~/.local/bin/xs-rs` is `0.1.0 (protocol 4, git e4bb9f3747dd)`, built from
  `rs/usb-progress`. Replace it with the pinned build once XDO-01 picks one (see
  `../xsyncv4/plan-xdo.md`).

## Test remote: `mac`, 192.168.2.1

M1 Max MacBook Pro: macOS 26.6.2, arm64, 10 cores, 64 GB. Use it for every two-host test until
apollo is back. Observed on 2026-12-08: passwordless ssh works, and `cargo`, `brew` and `ffmpeg` are
installed. `avifenc`, `avifdec`, `magick`, `fd` and `xs-rs` are missing. Later the same day, ssh to port 22
timed out (the Mac asleep or off the network?).

```bash
ssh 192.168.2.1 brew install libavif imagemagick fd
```

```bash
xs-rs --install 192.168.2.1
```

Checks:

```bash
ssh 192.168.2.1 'avifenc --help | grep -E -- "--qcolor|--yuv|--depth"; avifdec --version; magick -version | head -1'
```

```bash
ssh 192.168.2.1 '~/.local/bin/xs-rs --version'
```

The second check must print the same commit as `xs-rs --version` here.

Expect the mismatch check (E8) to flag this worker. Homebrew's libavif and libaom on arm64 are
different builds from CachyOS's, so the calibration hashes will differ. That makes the Mac a good
test of the confirmation prompt, but it should not be accepted for a production run without
comparing its output.

## Production remote: `apollo`

Arch Linux on a Ryzen 9 7900X (24 threads). Reach it as `apollo`, the `~/.ssh/config` alias for its 10G
address 192.168.3.1 (this box's USB 10G adapter `enp20s0u1` is 192.168.3.2). Its LAN address
192.168.1.115 does not answer from here. The Mac is on a separate 10G link to apollo (192.168.2.0/24).

- The X540's interface names change between boots (`enp25s0f*` or `enp24s0f*`; apollo dual-boots
  macOS, which moves PCI bus numbers). So since 2026-12-09 apollo's NetworkManager profiles match ports
  by MAC address, not by name:
  - `freya-test` (192.168.3.1, this box's link) is port 1, `a0:36:9f:e5:2e:1a`;
  - `mac10g-x540` (in the `mac10g` bond, 192.168.2.3, the Mac's link) is port 0, `a0:36:9f:e5:2e:18`;
  - `freya-usb10g` (192.168.2.4) is this box's USB adapter, `00:e0:4c:68:00:0f`, if it is ever plugged
    into apollo instead.
- If apollo drops out after a restart, an IPv6 link-local login still works with no addresses set up:
  `ping -6 ff02::1%enp20s0u1` finds it, then `ssh -o HostKeyAlias=192.168.1.115 'sanjee@fe80::…%enp20s0u1'`.
- macOS on apollo is not a worker: the encoder there would be a clang build (this box's is GCC 16), so
  its output is not expected to be byte-identical. `scripts/setup-macos-worker.sh` builds the tools for
  a try; it was never finished, as macOS crashed.

Set up on 2026-12-08:
- `libavif` 1.4.2 (aom 3.15.2), `imagemagick` 7.1.2-34 and `fd` 10.5.0, at the versions of apollo's package
  database (synced 2026-10-22). apollo's own downloads were too slow, so the packages and their
  signatures came from the Arch Linux Archive snapshot of that day, fetched here and installed with
  `pacman -U`:

  ```bash
  curl -fLO "https://archive.archlinux.org/repos/2026/10/22/extra/os/x86_64/<package>.pkg.tar.zst{,.sig}"
  ```

- xs-rs: the pinned build (`git f8759509e268`), copied from `~/.local/bin/xs-rs` here. Do not use
  `xs-rs --install apollo` for this: it installs the GitHub 0.1.0 release, which reports no commit.

- ghostscript 10.08.0 (same way), for the sRGB profile `/usr/share/ghostscript/iccprofiles/srgb.icc`,
  which this box uses. Without it, apollo fell back to colord's profile, and gray ICC pages differed.

Byte identity: CachyOS's build of libavif 1.4.2 here and Arch's on apollo encode some pages differently
(2 of 770 in the rehearsal). Tested with libraries loaded from a temporary folder on apollo: Arch's aom
3.15.3 and this box's libaom and libyuv change nothing, and this box's `libavif.so` gives identical bytes.
So apollo now runs this box's package, `libavif-1.4.2-1.1-x86_64_v4` (AVX-512, which the 7900X has). Its
CachyOS signature was checked here with `pacman-key --verify`. It was copied over and installed on apollo
with `pacman -U --arch x86_64_v4`, which needs no CachyOS key there (`LocalFileSigLevel = Optional`). Every
library it links is present on apollo. A `pacman -Syu` on apollo replaces it with Arch's build: install it
again afterwards, or expect `xdis doctor` to report apollo as not byte-identical.

Use the same checks as for the Mac, with `apollo` as the host.

## The TV: apollo's display shows the run

apollo's HDMI output (a 75" TV, 3840×2160 at 1.7× in KDE Plasma on Wayland) shows the coordinator's
live view, set up on 2026-12-09:
- The coordinator writes its full-screen view's frame to `live.json` beside the ledger about once a
  second (`~/.local/state/xdo/live.json` here). `xdis view` draws it at its own terminal's size.
- On apollo, `~/.local/bin/xdis-tv` (`scripts/xdis-tv`) opens kitty full screen (Hack, 7 pt, black) and
  runs `ssh -tt sanjee@192.168.3.2` with the key `~/.ssh/id_xdis_view`, again whenever the
  connection ends. It holds a logind idle inhibitor, so the screen does not blank.
- In this box's `~/.ssh/authorized_keys` that key is
  `restrict,pty,command="cd …/xdo && COLORTERM=truecolor exec target/release/xdis view"`: it can only
  show the view, with no shell and no forwarding.
- Start it from here: `ssh apollo 'systemd-run --user --unit=xdis-tv --collect
  --setenv=WAYLAND_DISPLAY=wayland-1 --setenv=XDG_RUNTIME_DIR=/run/user/1000 ~/.local/bin/xdis-tv'`.
  Stop it with `ssh apollo systemctl --user stop xdis-tv`. It does not start at login: no autostart
  entry was added.

## Production remote: `windows`, through WSL2

The Windows 11 machine downstairs (`DESKTOP-580JSSE`, 192.168.50.166): a Ryzen 9 7950X (16 cores, 32
threads, AVX-512, the same CPU as this box), 31 GiB, 1.1 TB free on C:, Wi-Fi only (Wi-Fi 6E, 216 Mbps link
when checked). Windows 11 Pro build 26300, an Insider build. Someone uses it: there is a console login and
a tmux session in its Ubuntu distro. Set up on 2026-12-08 (`plan-windows.md`), without restarting WSL or
changing anything on the Windows side.

What was already there:
- WSL 3.0.5, with an `Ubuntu` distro (the default, in use, its own sshd on 2222) and an `archlinux` one.
  xdis uses `archlinux` only.
- The Windows OpenSSH server, running as a service, with `DefaultShell` set to `bash.exe`, so
  `ssh Yoges@192.168.50.166` lands in Ubuntu as `sanjee`.
- Sleep and hibernation off, and Windows Update's active hours 09:00-02:00.

**About 80% of it** (the user's choice, raised from half on 2026-12-08). Everything xdis runs there is in
the `archlinux` distro's `user-1000.slice`, limited by `/etc/systemd/system/user-1000.slice.d/50-xdis.conf`:
`CPUQuota=2200%` by day (none at night, see below), `MemoryHigh=10G`, `MemoryMax=12G`. The worker has
32 slots (22 until 2026-12-09).
- Windows spends extra CPU outside the VM, running it and relaying and encrypting its traffic a second
  time in its OpenSSH server. So each encoder costs about 3.4% of the machine, where one thread is 3.1%.
  With every slot encoding, Windows' total CPU (`\Processor(_Total)\% Processor Time`, 2 s samples,
  including about 6% of its own use) was:

  | slots and quota | average | peak |
  |---|---|---|
  | 15 encoding, 16 threads | 42.5% | 58% |
  | 14, 14 threads | 49.8% | 52% |
  | 12, 12 threads (the half setting) | 43.2% | 44.8% |
  | 22, 22 threads (the setting kept) | 76.6% | 79% |

  | 32 (no limit) | 100% | 100% |

- **Changed live with `scripts/windows-cpu`** (since 2026-12-09), with no restart:
  - The worker has 32 slots, so the slice's limit alone decides its share. Running encoders speed up or
    slow down within a second.
  - `windows-cpu 80` (about 80% of Windows' total), `windows-cpu 23t` (threads), `windows-cpu max`.
    With no argument it shows the setting.
  - It edits the drop-in through `wsl.exe -u root`, so a setting also holds after a restart.
- **On a schedule**, the user's from 2026-12-09: 80% from 09:00 to midnight and all of it from midnight
  to 09:00 (local time).
  - `systemd/xdis-windows-cpu.timer`, installed as a user timer here (lingering is on), runs
    `windows-cpu auto` at 00:00 and 09:00.
  - It retries every minute until Windows answers. `auto` decides by the time it runs, so a late retry
    is still right.
  - A setting made by hand lasts until the next 00:00 or 09:00.
  - At 32 slots with no limit, memory in the slice peaked at 6.2 GiB, under `MemoryMax=12G`.

- Inside the slice, `nproc` honours the quota and prints the quota in threads.
- `.wslconfig` is not used for this: changing it needs `wsl --shutdown`, which would end the Ubuntu
  session, and it would limit Ubuntu too.
- The VM's 15 GiB are shared with Ubuntu. The slice peaked at 3.6 GiB with 22 encoding.

How the coordinator reaches it: there is no port forward, firewall rule or keep-alive task on Windows.
- Arch's sshd runs as a normal service on port **2223** inside WSL, keys only.
- `~/.ssh/config` here has `Host windows`, whose `ProxyCommand` is
  `scripts/wsl-proxy.sh Yoges@192.168.50.166 archlinux 2223`.
  - It logs in to Windows and runs `wsl.exe -d archlinux -u root -- /usr/local/bin/xdis-wsl-keeper 2223`.
    - This starts WSL, the distro and sshd if they were stopped (it needs no desktop login).
    - It prints the distro's address on WSL's NAT switch, which changes when WSL restarts.
    - Then it **stays** while any connection to sshd lasts, and ends by itself 15-45 s after the last one.
      WSL stops a distro about 15 s after its last `wsl.exe` process ends, open ssh connections or not.
      Without the keeper, a connection was cut after 18 s. With it, one lasted 6 minutes, and the keepers
      were gone once nothing was connected.
  - Then it connects with `ssh -W <that address>:2223` through the same Windows server.
- A connection takes 0.7 s, or 3.1 s when the distro was stopped.
- The host key (`windows-archlinux` in `known_hosts`) was read over the Windows login, which is already
  trusted.
- **Two routes that don't work, and why the script avoids them.** Both go through WSL's Windows-to-Linux
  relay.
  - `wsl.exe … /usr/sbin/sshd -i` over a pipe: a closed connection never reaches the distro. After a lost
    heartbeat, the old worker and its xs-rs servers lived on, and every reconnect was refused ("another
    worker is serving run …").
  - `ssh -W 127.0.0.1:2223` (WSL's localhost forwarding): with data flowing both ways at once, it stalls
    for good. 60 MB each way got stuck after 49 MB, so heartbeats stopped after about 30 s of encoding.
  - Over the distro's own address, 60 MB each way takes 15-17 s, the same as a plain Windows login.
  - A dead link (the client and its proxy killed together) ends the remote session.
- `scp` and `sftp` to the Windows login hang (the subsystem goes through `bash.exe`). To copy files, pipe
  `tar` through `ssh`, which is binary-safe.

Packages: the same as apollo, set up by `scripts/setup-wsl-arch.sh`, run as root in the distro. A copy is in
`C:\Users\Yoges\xdis-setup\` with the files it installs. It is idempotent.
- The distro was upgraded to apollo's Arch Linux Archive snapshot (2026-10-22), which is pinned in its
  mirrorlist.
- Then this box's `libavif-1.4.2-1.1-x86_64_v4` (CachyOS-signed, checked here) was installed with
  `pacman -U --arch x86_64_v4`.
- `IgnorePkg = libavif aom imagemagick ghostscript` keeps an upgrade from replacing them.
- xs-rs is the pinned build (`f8759509e268`), in `~/.local/bin/xs-rs`.

Byte identity: `xdis doctor` gives fingerprint `f0e070c5f0066365`, and its four calibration hashes match
this box's. Only version strings, the kernel and the OS differ, as with apollo. The 5 rehearsal archives
(770 pages) were encoded once by this box alone and once by `windows` alone: all 770 AVIF pages are
byte-identical.

Speed: `windows` alone did the 770 pages in about 75 s at 12 slots. This box did them in 182 s, at 4 slots
beside the live run. The link carried 304 MiB out and 187 MiB back in that time. Over the Wi-Fi, 100 MB
takes about 7 s one way.

Inside a VM there are no `hwmon` sensors or thermal zones, so the view shows no temperature for it. The
clock reads a constant 4.49 GHz, and the per-CPU meters show all 32 vCPUs, although the slice uses at
most 22 threads' worth in total.

Checks:

```bash
ssh windows 'pacman -Q libavif aom imagemagick ghostscript; nproc; cat /proc/self/cgroup'
```

```bash
xdis doctor
```
