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
