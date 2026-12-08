# Real acceptance (plan.md E12.3)

The manual run that must pass before xdis touches the full Dekai library. It needs both workers set up as
in `hosts.md`, and someone at apollo's network cable. It never runs against the live Dekai tree: every
step works on copies.

## 0. Before you start

`tank` must be otherwise quiet: no scrub (`zpool status tank`), no czbtoavif, and no other heavy jobs.
On 2026-12-08 a scrub plus czbtoavif held ZFS writes to about 12 MB/s, and the run could not finish.
Keep the ledger off `tank` (the default, `~/.local/state/xdis`, is on `/home`).

```bash
xdis doctor
```

Every worker must connect, and the 64 KiB xs-rs probe must pass. A fingerprint difference is expected for
the Mac (`hosts.md`). For apollo there should be none.

## 1. The set

Make three copies of the same 50 unconverted archives, including the largest one available (on
2026-12-08 that was Detective Conan, 23.8 GB). The set picked then is in `/mnt/raid6/xdis-accept/set.tsv`: `a/` for xdis
with interruptions, `b/` for an uninterrupted xdis run, and `c/` for czbtoavif. An archive is unconverted
when it still has JPEG or PNG members.

```bash
export ACC=/mnt/raid6/xdis-accept DEKAI="/mnt/raid6/comics/Dekai Manga Archive [Fall 2020]"
```

```bash
mkdir -p "$ACC"/{a,b,c} && fd -e cbz -e zip . "$DEKAI" -x sh -c 'unzip -Z1 "$1" | grep -qiE "\.(jpe?g|png)$" && stat -c "%s %n" "$1"' sh {} | sort -rn > "$ACC/candidates.txt"
```

```bash
{ head -1 "$ACC/candidates.txt"; sed 1d "$ACC/candidates.txt" | shuf -n 49; } | cut -d' ' -f2- > "$ACC/set.txt"
```

```bash
while read -r f; do for d in a b c; do cp --reflink=auto "$f" "$ACC/$d/"; done; done < "$ACC/set.txt"
```

Check first that the names in `set.txt` are unique: the copies are flat.

## 2. The uninterrupted reference and the throughput

```bash
time xdis run comics-avif --in-place "$ACC/b"
```

```bash
time czbtoavif "$ACC/c"
```

(Use czbtoavif the way it runs on Dekai: same flags and job count.)

Record both times and the size before and after (the run's summary line). While `b` runs, check that both
machines stay at or above 90% busy while archives still have pending pages: the worker rows of the live
display, and `htop` on apollo.

## 3. Interruptions

Run on `a`, and after each step run the same command again. It must say it is resuming.

1. Ctrl-C once while tasks are in flight. The run drains and exits with 130.
2. Ctrl-C twice. The run aborts and exits with 130.
3. Unplug apollo's cable for 60 s mid-run, then plug it back. The run must carry on, with apollo's tasks
   requeued (`xdis status` shows them), and finish.

```bash
xdis run comics-avif --in-place "$ACC/a"
```

## 4. The result

Every archive in `a` and `b` must verify, and must match its source's member names and order, with
the E2.2 renames. `a` must equal `b` member by member (same AVIF bytes, per fingerprint group: compare
only archives that the same group encoded):

```bash
for f in "$ACC"/b/*; do diff <(unzip -lv "$f" | awk 'NR>3 && NF>=8 {print $7, $8}') <(unzip -lv "$ACC/a/${f##*/}" | awk 'NR>3 && NF>=8 {print $7, $8}') > /dev/null || echo "differs: ${f##*/}"; done
```

No output means every member has the same CRC-32 and name in the same order. `xdis status` must show the
runs completed, and `xdis clean` must find nothing left behind.

## 5. xd on two hosts (E13)

The same comparison as the E13.9 tests, with the real remote:

```bash
mkdir -p "$ACC/xd" && cd "$ACC/xd" && for i in $(seq 100); do head -c 100000 /dev/urandom | base64 > "f$i.txt"; done
```

```bash
cp -a "$ACC/xd" "$ACC/xd-fd" && (cd "$ACC/xd-fd" && fd -e txt -x gzip -k -n -9 {}) && cd "$ACC/xd" && xd -e txt -x gzip -k -n -9 {} \; -j 32
```

```bash
diff -r "$ACC/xd" "$ACC/xd-fd" && echo same
```

Then remove `$ACC` when everything has been recorded in plan.md's step 9 notes.
