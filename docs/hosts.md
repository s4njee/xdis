# Hosts

What each machine needs before xdo can use it (plan.md E0.2 and E0.3). Once a worker is in the config,
`xdo doctor` checks it: it connects, compares fingerprints against the first worker, and round-trips 64 KiB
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

## Production remote: `apollo`, 192.168.1.115

Arch Linux on a Ryzen 9 7900X (24 threads). **Unreachable since 2026-12-08** (ssh to port 22 times
out).

```bash
ssh 192.168.1.115 sudo pacman -S --needed libavif imagemagick fd
```

```bash
xs-rs --install 192.168.1.115
```

Use the same checks as for the Mac.
