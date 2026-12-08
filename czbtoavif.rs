// Compile: rustc --edition=2021 -O czbtoavif.rs -o czbtoavif
// Run:     ./czbtoavif INPUT_ZIP_CBZ_OR_DIRECTORY OUTPUT_DIRECTORY [--comics 2] [--jobs 16]
//          ./czbtoavif --in-place INPUT_ZIP_CBZ_OR_DIRECTORY [--comics 2] [--jobs 16] [--smaller-only]
// Requires Python 3 (standard ZIP library), avifenc with libaom, and avifdec.
// Grayscale ICC fallback uses ImageMagick and a system sRGB ICC profile.
// Set CZBTOAVIF_SRGB_ICC to point to a different sRGB profile if needed.
// In-place mode checks each complete replacement and atomically renames it
// over its input. It does not retain a backup.
// Directory runs checkpoint under $XDG_CACHE_HOME/czbtoavif (or ~/.cache/czbtoavif).
// On restart, only paths and file metadata are read for unchanged archives.
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{self, Command, Output, Stdio};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_COMICS: usize = 2;
const DEFAULT_JOBS: usize = 16;
const USAGE: &str = "Usage:\n\
    czbtoavif INPUT OUTPUT_DIRECTORY [--comics N] [--jobs N] [--no-resume]\n\
    czbtoavif --in-place INPUT [--comics N] [--jobs N] [--smaller-only] [--no-resume]\n\
    INPUT can be a ZIP/CBZ file or a directory containing them.\n\
    Encodes still JPEG/PNG pages as q85, 10-bit, 4:4:4 AVIF.\n\
    --in-place      Replaces each verified archive at its original path, without a backup.\n\
    --smaller-only  In in-place mode, keep the original if the replacement is not smaller.\n\
    --no-resume     Ignore and do not update directory-run checkpoints.\n\
    --comics N      Maximum active comics (1-256, default 2).\n\
    --jobs N        Shared page workers across all comics (1-256, default 16).";

const ZIP_HELPER: &str = r#"
import os
import re
import shutil
import stat
import struct
import sys
import zipfile
from pathlib import Path, PurePosixPath

action, original, raw_scratch = sys.argv[1:]
scratch = Path(raw_scratch)
IMAGE_SUFFIXES = {'.jpg', '.jpeg', '.png'}

def member_key(info):
    raw = info.filename
    # Do not republish entries whose names could escape a reader's extraction root.
    parts = raw.rstrip('/').split('/')
    if ('\0' in raw or '\\' in raw or not parts or
        any(p in ('', '.', '..') for p in parts) or re.match(r'^[A-Za-z]:', raw) or
        stat.S_ISLNK(info.external_attr >> 16)):
        raise ValueError('unsafe ZIP member: ' + repr(raw))
    return '/'.join(parts).casefold()

def animated_png(archive, info):
    with archive.open(info) as stream:
        if stream.read(8) != b'\x89PNG\r\n\x1a\n':
            raise ValueError('broken PNG signature: ' + repr(info.filename))
        while True:
            header = stream.read(8)
            if len(header) != 8:
                raise ValueError('truncated PNG headers: ' + repr(info.filename))
            size, chunk = struct.unpack('>I4s', header)
            if chunk == b'acTL':
                return True
            if chunk in (b'IDAT', b'IEND'):
                return False
            # ZIP reads are bounded by the member, including on malformed PNGs.
            if size + 4 > info.file_size - stream.tell():
                raise ValueError('invalid PNG chunk: ' + repr(info.filename))
            stream.seek(size + 4, os.SEEK_CUR)

if action == 'prepare':
    import json
    with zipfile.ZipFile(original, 'r') as archive:
        entries = archive.infolist()
        src_names = set()
        for info in entries:
            key = member_key(info)
            if key in src_names:
                raise ValueError('duplicate ZIP member name: ' + repr(info.filename))
            src_names.add(key)
        planned = []
        destinations = set()
        for entry_index, info in enumerate(entries):
            path = PurePosixPath(info.filename)
            suffix = path.suffix.lower()
            if info.is_dir() or suffix not in IMAGE_SUFFIXES:
                continue
            if suffix == '.png' and animated_png(archive, info):
                continue
            target = str(path.with_suffix('.avif'))
            if target.casefold() in src_names or target.casefold() in destinations:
                target = info.filename + '.avif'
            sequence = 1
            while target.casefold() in src_names or target.casefold() in destinations:
                sequence += 1
                target = info.filename + '.' + str(sequence) + '.avif'
            destinations.add(target.casefold())
            idx = len(planned)
            safe_ext = 'png' if suffix == '.png' else 'jpg'
            with archive.open(info, 'r') as i, (scratch / f'{idx}.{safe_ext}').open('wb') as o:
                shutil.copyfileobj(i, o, length=1024 * 1024)
            planned.append((entry_index, info.filename, info.CRC, info.file_size, idx, target))
    (scratch / 'plan.json').write_text(json.dumps(planned, ensure_ascii=True), encoding='utf-8')
    for entry_index, *_ in planned:
        # Compare against the bytes the page occupied inside the input ZIP,
        # not its size after extracting. Output AVIF entries are ZIP_STORED.
        info = entries[entry_index]
        # JSON quoting keeps tabs, line breaks and controls out of the protocol.
        print(f'{info.compress_size}\t{json.dumps(info.filename, ensure_ascii=True)}')

elif action == 'pack':
    import json
    planned = {job[0]: job for job in json.loads((scratch / 'plan.json').read_text(encoding='utf-8'))}
    with zipfile.ZipFile(original, 'r') as source, zipfile.ZipFile(
        scratch / 'book.part', 'w', compression=zipfile.ZIP_STORED, allowZip64=True
    ) as target:
        target.comment = source.comment
        for idx, old in enumerate(source.infolist()):
            job = planned.get(idx)
            if job and (old.filename, old.CRC, old.file_size) != tuple(job[1:4]):
                raise ValueError('the source ZIP changed during processing')
            new = zipfile.ZipInfo(job[5] if job else old.filename, old.date_time)
            new.comment = old.comment
            new.create_system = old.create_system
            new.external_attr = old.external_attr
            new.internal_attr = old.internal_attr
            if old.is_dir():
                target.writestr(new, b'')
            elif job:
                f = scratch / f'{job[4]}.avif'
                new.file_size = f.stat().st_size
                with f.open('rb') as i, target.open(new, 'w', force_zip64=new.file_size >= 2**30) as o:
                    shutil.copyfileobj(i, o, length=1024 * 1024)
            else:
                new.file_size = old.file_size
                new.compress_type = (zipfile.ZIP_DEFLATED if PurePosixPath(old.filename).suffix.lower()
                                     in ('.xml', '.txt', '.json', '.opf', '.html') else zipfile.ZIP_STORED)
                with source.open(old) as i, target.open(new, 'w', force_zip64=new.file_size >= 2**30) as o:
                    shutil.copyfileobj(i, o, length=1024 * 1024)
        if len(target.infolist()) != len(source.infolist()):
            raise ValueError('unexpected output entry count')
elif action == 'verify':
    with zipfile.ZipFile(scratch / 'book.part', 'r') as replacement:
        bad = replacement.testzip()
        if bad is not None:
            raise ValueError('replacement ZIP failed its CRC check: ' + repr(bad))
else:
    raise ValueError('unknown ZIP helper action: ' + action)
"#;

type Res<T> = Result<T, String>;

#[derive(Debug)]
struct Config {
    input: PathBuf,
    output: Option<PathBuf>,
    smaller_only: bool,
    resume: bool,
    comics: usize,
    jobs: usize,
}

fn args() -> Res<Option<Config>> {
    let mut it = env::args_os().skip(1);
    let mut positional = Vec::new();
    let mut in_place = false;
    let mut smaller_only = false;
    let mut resume = true;
    let mut comics = None;
    let mut jobs = None;
    let mut options = true;
    while let Some(a) = it.next() {
        if options {
            match a.to_str() {
                Some("--") => {
                    options = false;
                    continue;
                }
                Some("--help" | "-h") => return Ok(None),
                Some("--in-place") => {
                    in_place = true;
                    continue;
                }
                Some("--smaller-only") => {
                    smaller_only = true;
                    continue;
                }
                Some("--no-resume") => {
                    resume = false;
                    continue;
                }
                Some(v @ ("--comics" | "--jobs")) => {
                    let count = if v == "--comics" {
                        &mut comics
                    } else {
                        &mut jobs
                    };
                    if count.is_some() {
                        return Err(format!("repeated option: {v}. Use --help."));
                    }
                    *count = Some(
                        it.next()
                            .and_then(|v| v.to_str()?.parse::<usize>().ok())
                            .filter(|v| (1..=256).contains(v))
                            .ok_or_else(|| format!("{v} must be between 1 and 256"))?,
                    );
                    continue;
                }
                Some(v) if v.starts_with('-') => {
                    return Err(format!("unknown or repeated option: {v}. Use --help."))
                }
                _ => {}
            }
        }
        positional.push(PathBuf::from(a));
    }
    if smaller_only && !in_place {
        return Err("--smaller-only requires --in-place".into());
    }
    if positional.len() != if in_place { 1 } else { 2 } {
        return Err(USAGE.into());
    }
    let mut paths = positional.into_iter();
    Ok(Some(Config {
        input: paths.next().unwrap(),
        output: paths.next(),
        smaller_only,
        resume,
        comics: comics.unwrap_or(DEFAULT_COMICS),
        jobs: jobs.unwrap_or(DEFAULT_JOBS),
    }))
}

fn run_command(c: &mut Command) -> Res<Output> {
    let program = c.get_program().to_string_lossy().into_owned();
    let result = c
        .output()
        .map_err(|e| format!("could not run {program}: {e}"))?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let stdout = String::from_utf8_lossy(&result.stdout);
        let message = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(format!("{program} exited {}\n{message}", result.status));
    }
    Ok(result)
}

fn check_tools() -> Res<()> {
    run_command(Command::new("python3").args(["-c", "import zipfile, pathlib"]))?;
    let help = run_command(Command::new("avifenc").arg("--help"))?;
    let mut msg = help.stdout;
    msg.extend(help.stderr);
    let help = String::from_utf8_lossy(&msg);
    if !help.contains("--qcolor") || !help.contains("--yuv") || !help.contains("--depth") {
        return Err(
            "avifenc must support --qcolor, --yuv, and --depth. Install a recent libavif.".into(),
        );
    }
    run_command(Command::new("avifdec").arg("--version"))?;
    Ok(())
}

fn archive_extension(p: &Path) -> bool {
    p.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("cbz") || s.eq_ignore_ascii_case("zip"))
}

struct Book {
    ordinal: usize,
    src: PathBuf,
    dst: PathBuf,
    label: String,
    resume: Option<Arc<DirectoryRun>>,
}

impl Book {
    fn fingerprint(&self, source: &fs::Metadata, output: Option<&fs::Metadata>) -> u64 {
        let mut hash = DefaultHasher::new();
        self.src.hash(&mut hash);
        file_stamp(source, &mut hash);
        output.is_some().hash(&mut hash);
        if let Some(meta) = output {
            file_stamp(meta, &mut hash);
        }
        hash.finish()
    }
}

// Resume needs only stat calls, not ZIP reads. On Unix, inode and change time
// also catch file replacements and in-place edits that preserve size and mtime.
fn file_stamp(meta: &fs::Metadata, hash: &mut DefaultHasher) {
    meta.len().hash(hash);
    meta.modified().ok().hash(hash);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()).hash(hash);
    }
}

fn fingerprint(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

// Bump this namespace if what counts as an archive being finished changes.
fn resume_root() -> Option<PathBuf> {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            #[cfg(windows)]
            if let Some(appdata) = env::var_os("LOCALAPPDATA") {
                return Some(PathBuf::from(appdata));
            }
            env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache"))
        })
        .map(|root| root.join("czbtoavif").join("resume-v1"))
}

#[derive(Default)]
struct Checkpoint {
    archives: HashSet<u64>,
    directories: HashSet<u64>,
}

impl Checkpoint {
    fn load(path: &Path) -> io::Result<Self> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut checkpoint = Self::default();
        for record in contents.lines() {
            let Some((kind, hex)) = record.split_once(' ') else {
                continue;
            };
            if hex.len() == 16 {
                if let Ok(hash) = u64::from_str_radix(hex, 16) {
                    match kind {
                        "a" => checkpoint.archives.insert(hash),
                        "d" => checkpoint.directories.insert(hash),
                        _ => false,
                    };
                }
            }
        }
        Ok(checkpoint)
    }
}

struct DirectoryRun {
    path: PathBuf,
    expected: usize,
    done: Mutex<BTreeMap<PathBuf, u64>>,
}

impl DirectoryRun {
    fn record(&self, src: &Path, hash: u64) -> io::Result<()> {
        let mut done = self.done.lock().unwrap();
        done.insert(src.to_path_buf(), hash);
        // Append each result immediately. The initial newline isolates any
        // partial tail left by Ctrl-C. Failed jobs never enter the checkpoint.
        let mut record = format!("\na {hash:016x}\n");
        if done.len() == self.expected {
            record.push_str(&format!("d {:016x}\n", fingerprint(&*done)));
        }
        fs::create_dir_all(self.path.parent().unwrap())?;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(record.as_bytes())
    }
}

fn display(p: &Path) -> String {
    p.to_string_lossy()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

// Resolve existing symlinks without making any directories. Check that the
// destination is separate from the source before the first write.
fn resolve_target(p: &Path) -> Res<PathBuf> {
    let absolute = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir().map_err(|e| e.to_string())?.join(p)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                current.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                current.push(name);
                match current.symlink_metadata() {
                    Ok(_) => {
                        current = current
                            .canonicalize()
                            .map_err(|e| format!("resolve {}: {e}", display(&current)))?
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("resolve {}: {e}", display(&current))),
                }
            }
            _ => current.push(component.as_os_str()),
        }
    }
    Ok(current)
}

fn new_output_dir(path: &Path, root: &Path) -> Res<()> {
    let path = path.strip_prefix(root).map_err(|e| e.to_string())?;
    let mut current = root.to_path_buf();
    for part in path.components() {
        current.push(part.as_os_str());
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let meta = current
                    .symlink_metadata()
                    .map_err(|e| format!("check {}: {e}", display(&current)))?;
                if !meta.is_dir() {
                    return Err(format!(
                        "output parent must be a real directory: {}",
                        display(&current)
                    ));
                }
            }
            Err(e) => return Err(format!("create {}: {e}", display(&current))),
        }
    }
    Ok(())
}

#[derive(Default)]
struct Gathered {
    books: VecDeque<Book>,
    empty: usize,
    set_bytes: u128,
    cached_archives: usize,
    cached_dirs: usize,
}

fn gather(input: &Path, output: Option<&Path>, smaller_only: bool, resume: bool) -> Res<Gathered> {
    let dir_mode = input.is_dir();
    if !dir_mode && !(input.is_file() && archive_extension(input)) {
        return Err("input must be a directory or a .zip/.cbz file".into());
    }
    let cache = if dir_mode && resume {
        resume_root()
    } else {
        None
    };
    let mut gathered = Gathered::default();
    let mut seen = HashSet::new();
    let mut dirs = vec![input.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let mut found = Vec::new();
        if dir_mode {
            for entry in fs::read_dir(&dir).map_err(|e| format!("read {}: {e}", display(&dir)))? {
                let entry = entry.map_err(|e| format!("read {}: {e}", display(&dir)))?;
                let path = entry.path();
                let kind = entry
                    .file_type()
                    .map_err(|e| format!("read {}: {e}", display(&path)))?;
                if kind.is_dir() {
                    if !entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".czbtoavif-work-")
                        && cache.as_deref() != Some(path.as_path())
                    {
                        dirs.push(path);
                    }
                } else if kind.is_file() && archive_extension(&path) {
                    found.push(path);
                }
            }
        } else {
            found.push(input.to_path_buf());
        }

        let mut candidates = Vec::new();
        for src in found {
            let before = src
                .symlink_metadata()
                .map_err(|e| format!("read {}: {e}", display(&src)))?;
            if !before.is_file() {
                return Err(format!(
                    "source is no longer a regular file: {}",
                    display(&src)
                ));
            }
            if before.len() == 0 {
                gathered.empty += 1;
                continue;
            }
            let relative = if dir_mode {
                src.strip_prefix(input).map_err(|e| e.to_string())?
            } else {
                Path::new(src.file_name().ok_or("input has no file name")?)
            };
            let label = relative
                .file_name()
                .map(|x| display(Path::new(x)))
                .unwrap_or_else(|| display(relative));
            let dst = output.map_or_else(
                || src.clone(),
                |root| root.join(relative).with_extension("cbz"),
            );
            if output.is_some() && src == dst {
                return Err(format!("output would replace input: {}", display(&src)));
            }
            // Include cached books in collision detection, too.
            if output.is_some() && !seen.insert(dst.clone()) {
                return Err(format!("more than one input maps to {}", display(&dst)));
            }
            gathered.set_bytes += u128::from(before.len());
            candidates.push((
                Book {
                    ordinal: 0,
                    src,
                    dst,
                    label,
                    resume: None,
                },
                before,
            ));
        }
        let state_path = cache.as_ref().map(|root| {
            let key = fingerprint((input, output, smaller_only, &dir));
            root.join(format!("{key:016x}.log"))
        });
        let Some(state_path) = state_path.filter(|_| !candidates.is_empty()) else {
            gathered
                .books
                .extend(candidates.into_iter().map(|(book, _)| book));
            continue;
        };
        let checkpoint = Checkpoint::load(&state_path).unwrap_or_else(|e| {
            eprintln!(
                "Could not read resume checkpoint for {}: {e}",
                display(&dir)
            );
            Checkpoint::default()
        });
        let expected = candidates.len();
        let mut current = BTreeMap::new();
        if !checkpoint.archives.is_empty() || !checkpoint.directories.is_empty() {
            for (book, source) in &candidates {
                let dest = if output.is_some() {
                    match book.dst.symlink_metadata() {
                        Ok(meta) if meta.is_file() => Some(meta),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                        // Let the normal worker report unexpected output types or errors.
                        _ => continue,
                    }
                } else {
                    None
                };
                current.insert(book.src.clone(), book.fingerprint(source, dest.as_ref()));
            }
        }
        if current.len() == expected && checkpoint.directories.contains(&fingerprint(&current)) {
            gathered.cached_dirs += 1;
            gathered.cached_archives += expected;
            continue;
        }
        current.retain(|_, hash| checkpoint.archives.contains(hash));
        gathered.cached_archives += current.len();
        let run = Arc::new(DirectoryRun {
            path: state_path,
            expected,
            done: Mutex::new(current),
        });
        {
            let done = run.done.lock().unwrap();
            for (mut book, _) in candidates {
                if !done.contains_key(&book.src) {
                    book.resume = Some(run.clone());
                    gathered.books.push_back(book);
                }
            }
        }
    }
    let books = gathered.books.make_contiguous();
    books.sort_by(|a, b| a.src.cmp(&b.src));
    for (idx, book) in books.iter_mut().enumerate() {
        book.ordinal = idx + 1;
    }
    Ok(gathered)
}

#[derive(Clone, Copy, Default)]
struct ByteStats {
    before: u128,
    after: u128,
}

impl ByteStats {
    fn from_sizes(before: u64, after: u64) -> Self {
        Self {
            before: before.into(),
            after: after.into(),
        }
    }

    fn add(&mut self, size: Self) {
        self.before += size.before;
        self.after += size.after;
    }
}

#[derive(Clone)]
struct Active {
    label: String,
    done: usize,
    pages: usize,
    phase: &'static str,
    errors: usize,
    page_sizes: ByteStats,
    staged_zip: Option<ByteStats>,
}

#[derive(Default)]
struct Progress {
    total: usize,
    written: usize,
    skipped: usize,
    not_smaller: usize,
    failed: usize,
    set_bytes: u128,
    in_place: bool,
    archive_sizes: ByteStats,
    slots: Vec<Option<Active>>,
    log_failures: Vec<String>,
    resume_warning: Option<String>,
}

impl Progress {
    fn settled(&self) -> usize {
        self.written + self.skipped + self.failed
    }

    fn set_sizes(&self) -> ByteStats {
        ByteStats {
            before: self.set_bytes,
            after: self.set_bytes.saturating_sub(self.archive_sizes.before)
                + self.archive_sizes.after,
        }
    }

    fn set_label(&self) -> &'static str {
        if self.in_place {
            "Set"
        } else {
            "Set (projected)"
        }
    }
}

struct PageSource {
    size: u64,
    name: Arc<str>,
}

struct Batch {
    staging: Arc<PathBuf>,
    next: usize,
    source_pages: Vec<PageSource>,
    done: mpsc::Sender<Res<ByteStats>>,
}

struct PageJob {
    staging: Arc<PathBuf>,
    number: usize,
    source_size: u64,
    source_name: Arc<str>,
    done: mpsc::Sender<Res<ByteStats>>,
}

#[derive(Default)]
struct PoolState {
    ready: VecDeque<Batch>,
    closed: bool,
}

#[derive(Default)]
struct PagePool {
    state: Mutex<PoolState>,
    work: Condvar,
}

impl PagePool {
    fn add(&self, batch: Batch) {
        self.state.lock().unwrap().ready.push_back(batch);
        self.work.notify_all();
    }
    fn pull(&self) -> Option<PageJob> {
        let mut s = self.state.lock().unwrap();
        loop {
            if let Some(mut book) = s.ready.pop_front() {
                let task = PageJob {
                    staging: book.staging.clone(),
                    number: book.next,
                    source_size: book.source_pages[book.next].size,
                    source_name: book.source_pages[book.next].name.clone(),
                    done: book.done.clone(),
                };
                book.next += 1;
                if book.next < book.source_pages.len() {
                    // Round-robin among comics with pages still waiting.
                    s.ready.push_back(book);
                }
                return Some(task);
            }
            if s.closed {
                return None;
            }
            s = self.work.wait(s).unwrap();
        }
    }
    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.work.notify_all();
    }
}

fn avif_encode(image: &Path, avif: &Path) -> Res<()> {
    run_command(
        Command::new("avifenc")
            .args([
                "--codec", "aom", "--qcolor", "85", "--qalpha", "100", "--yuv", "444", "--depth",
                "10", "--speed", "6", "--jobs", "1",
            ])
            .arg(image)
            .arg(avif),
    )?;
    Ok(())
}

fn srgb_profile() -> Res<PathBuf> {
    if let Some(p) = env::var_os("CZBTOAVIF_SRGB_ICC") {
        let p = PathBuf::from(p);
        return p
            .is_file()
            .then_some(p)
            .ok_or_else(|| "CZBTOAVIF_SRGB_ICC is not a file".into());
    }
    [
        "/usr/share/ghostscript/iccprofiles/srgb.icc",
        "/usr/share/color/icc/colord/sRGB.icc",
        "/usr/share/color/icc/sRGB.icc",
        "/usr/share/color/icc/sRGB.icm",
        "/usr/share/color/icc/ghostscript/srgb.icc",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
    .ok_or_else(|| "no system sRGB ICC profile found; set CZBTOAVIF_SRGB_ICC".into())
}

fn avif_encode_with_gray_profile(image: &Path, avif: &Path) -> Res<()> {
    let original_error = match avif_encode(image, avif) {
        Ok(()) => return Ok(()),
        Err(e) if e.contains("gray ICC profile") && e.contains("incompatible") => e,
        Err(e) => return Err(e),
    };
    // avifenc will not put a grayscale ICC profile in a color image. Transform
    // using the embedded profile and Little CMS, rather than ignoring it or
    // switching to 4:0:0. Stage a lossless truecolor PNG, retaining any alpha.
    let converted = avif.with_extension("srgb.png");
    let retry = || -> Res<()> {
        let profile = srgb_profile()?;
        run_command(
            Command::new("magick")
                .args(["-limit", "thread", "1"])
                .arg(image)
                .arg("-profile")
                .arg(profile)
                .args(["-define", "png:color-type=6"])
                .arg(&converted),
        )?;
        avif_encode(&converted, avif)
    };
    let result = retry();
    let _ = fs::remove_file(&converted);
    result.map_err(|e| format!("{original_error}\nGrayscale-to-sRGB retry failed: {e}"))
}

fn encode(task: &PageJob) -> Res<ByteStats> {
    let png = task.staging.join(format!("{}.png", task.number));
    let jpeg = task.staging.join(format!("{}.jpg", task.number));
    let image = if png.is_file() { png } else { jpeg };
    let avif = task.staging.join(format!("{}.avif", task.number));
    let run = || -> Res<ByteStats> {
        avif_encode_with_gray_profile(&image, &avif)?;
        let r = run_command(
            Command::new("avifdec")
                .args(["--jobs", "1", "--info"])
                .arg(&avif),
        )?;
        let mut info = r.stdout;
        info.extend(r.stderr);
        let info = String::from_utf8_lossy(&info);
        let expected = |name: &str, value: &str| {
            info.lines().any(|line| {
                line.split_once(':').is_some_and(|(a, b)| {
                    a.trim()
                        .trim_start_matches('*')
                        .trim()
                        .eq_ignore_ascii_case(name)
                        && b.split_whitespace()
                            .next()
                            .is_some_and(|x| x.eq_ignore_ascii_case(value))
                })
            })
        };
        if !expected("Bit Depth", "10") || !expected("Format", "YUV444") {
            return Err(format!(
                "AVIF decoder did not confirm 10-bit YUV444\n{info}"
            ));
        }
        let encoded = fs::metadata(&avif)
            .map_err(|e| format!("measure encoded AVIF: {e}"))?
            .len();
        let _ = fs::remove_file(&image);
        Ok(ByteStats::from_sizes(task.source_size, encoded))
    };
    run().map_err(|e| format!("Page {} {}: {e}", task.number + 1, task.source_name))
}

struct Staging(PathBuf);
impl Staging {
    fn new(path: PathBuf) -> Res<Self> {
        fs::create_dir(&path)
            .map_err(|e| format!("create staging directory {}: {e}", display(&path)))?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

enum Outcome {
    Written { old: u64, new: u64 },
    NotSmaller,
    Skipped,
}

struct Completed {
    outcome: Outcome,
    fingerprint: Option<u64>,
}

struct ErrorLog {
    path: PathBuf,
    file: Mutex<Option<fs::File>>,
}

impl ErrorLog {
    fn record(&self, book: &Path, error: &str) -> io::Result<()> {
        let mut guard = self.file.lock().unwrap();
        if guard.is_none() {
            *guard = Some(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?,
            );
        }
        let file = guard.as_mut().unwrap();
        writeln!(file, "{}\n{error}\n", display(book))?;
        file.flush()
    }
}

struct Publishing {
    output: Option<PathBuf>,
    copy_staging: Option<PathBuf>,
    attempt: String,
    errors: ErrorLog,
    smaller_only: bool,
}

fn same_file(before: &fs::Metadata, now: &fs::Metadata) -> bool {
    if !now.is_file() || before.len() != now.len() || before.modified().ok() != now.modified().ok()
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (now.dev(), now.ino(), now.ctime(), now.ctime_nsec())
        {
            return false;
        }
    }
    true
}

fn update_slot(progress: &Mutex<Progress>, slot: usize, f: impl FnOnce(&mut Active)) {
    let mut p = progress.lock().unwrap();
    if let Some(book) = p.slots[slot].as_mut() {
        f(book);
    }
}

fn process_book(
    book: &Book,
    slot: usize,
    publishing: &Publishing,
    flags: &PagePool,
    progress: &Mutex<Progress>,
) -> Res<Completed> {
    let before =
        fs::symlink_metadata(&book.src).map_err(|e| format!("read input metadata: {e}"))?;
    if !before.is_file() {
        return Err("source is no longer a regular file".into());
    }
    let complete = |outcome, source: Option<&fs::Metadata>, dest: Option<&fs::Metadata>| {
        Ok(Completed {
            outcome,
            fingerprint: source
                .filter(|_| book.resume.is_some())
                .map(|source| book.fingerprint(source, dest)),
        })
    };
    if publishing.output.is_some() {
        match book.dst.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                return complete(Outcome::Skipped, Some(&before), Some(&meta))
            }
            Ok(_) => return Err("output path exists but is not a regular file".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("check output path: {e}")),
        }
    }
    let folder = book.src.parent().ok_or("source has no parent directory")?;
    let fresh = || -> Res<()> {
        let now =
            fs::symlink_metadata(&book.src).map_err(|e| format!("read input metadata: {e}"))?;
        if !same_file(&before, &now) {
            return Err("source archive changed while it was being processed".into());
        }
        Ok(())
    };
    let staging = Staging::new(if let Some(root) = &publishing.copy_staging {
        root.join(format!("{:06}", book.ordinal))
    } else {
        // Same parent and same filesystem as source for an atomic rename.
        folder.join(format!(
            ".czbtoavif-work-{}-{:06}",
            publishing.attempt, book.ordinal
        ))
    })?;
    let plan = run_command(
        Command::new("python3")
            .args(["-c", ZIP_HELPER, "prepare"])
            .arg(&book.src)
            .arg(&staging.0),
    )?;
    let source_pages: Vec<PageSource> = std::str::from_utf8(&plan.stdout)
        .map_err(|e| format!("bad page records from ZIP reader: {e}"))?
        .lines()
        .map(|line| {
            let (size, name) = line
                .split_once('\t')
                .ok_or("bad page record from ZIP reader")?;
            let size = size
                .parse::<u64>()
                .map_err(|e| format!("bad page size from ZIP reader: {e}"))?;
            Ok(PageSource {
                size,
                name: Arc::from(name),
            })
        })
        .collect::<Res<_>>()?;
    let count = source_pages.len();
    if count == 0 {
        fresh()?;
        return complete(Outcome::Skipped, Some(&before), None);
    }
    update_slot(progress, slot, |a| {
        a.pages = count;
        a.phase = "encoding";
    });
    let (tx, rx) = mpsc::channel();
    flags.add(Batch {
        staging: Arc::new(staging.0.clone()),
        next: 0,
        source_pages,
        done: tx,
    });
    let mut page_errors = 0;
    for _ in 0..count {
        let result = rx.recv().map_err(|e| format!("page worker stopped: {e}"))?;
        if let Err(e) = &result {
            page_errors += 1;
            if let Err(io_error) = publishing.errors.record(&book.src, e) {
                let mut p = progress.lock().unwrap();
                p.log_failures
                    .push(format!("{} ({io_error})\n{e}", display(&book.src)));
            }
        }
        update_slot(progress, slot, |a| {
            a.done += 1;
            match &result {
                Ok(sizes) => a.page_sizes.add(*sizes),
                Err(_) => a.errors += 1,
            }
        });
    }
    if page_errors != 0 {
        return Err(format!(
            "{page_errors} of {count} page encodes failed. Original retained."
        ));
    }
    update_slot(progress, slot, |a| a.phase = "packing");
    fresh()?;
    run_command(
        Command::new("python3")
            .args(["-c", ZIP_HELPER, "pack"])
            .arg(&book.src)
            .arg(&staging.0),
    )?;
    let part = staging.0.join("book.part");
    let file = fs::File::open(&part).map_err(|e| e.to_string())?;
    let bytes = file.metadata().map_err(|e| e.to_string())?.len();
    update_slot(progress, slot, |a| {
        a.staged_zip = Some(ByteStats::from_sizes(before.len(), bytes))
    });
    if publishing.smaller_only && bytes >= before.len() {
        fresh()?;
        return complete(Outcome::NotSmaller, Some(&before), None);
    }
    let written = Outcome::Written {
        old: before.len(),
        new: bytes,
    };
    let output_root = match &publishing.output {
        Some(root) => root,
        None => {
            update_slot(progress, slot, |a| a.phase = "verifying");
            run_command(
                Command::new("python3")
                    .args(["-c", ZIP_HELPER, "verify"])
                    .arg(&book.src)
                    .arg(&staging.0),
            )?;
            file.set_permissions(before.permissions())
                .map_err(|e| format!("preserve source permissions: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("sync replacement ZIP: {e}"))?;
            let parent =
                fs::File::open(folder).map_err(|e| format!("open source directory: {e}"))?;
            fresh()?;
            fs::rename(&part, &book.src)
                .map_err(|e| format!("atomically replace source (original retained): {e}"))?;
            parent.sync_all().map_err(|e| {
                format!("replacement was published, but directory sync failed: {e}")
            })?;
            return complete(written, file.metadata().ok().as_ref(), None);
        }
    };
    fresh()?;
    let target_parent = book.dst.parent().ok_or("output has no parent directory")?;
    new_output_dir(target_parent, output_root)?;
    file.sync_all().map_err(|e| format!("sync CBZ: {e}"))?;
    match fs::hard_link(&part, &book.dst) {
        Ok(()) => {
            // Unlinking the staged hard link changes the output inode's ctime.
            drop(staging);
            let dest = file.metadata().ok();
            complete(written, dest.as_ref().map(|_| &before), dest.as_ref())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match book.dst.symlink_metadata() {
            Ok(meta) if meta.is_file() => complete(Outcome::Skipped, Some(&before), Some(&meta)),
            _ => Err(format!("output path exists but is not a regular file: {e}")),
        },
        Err(e) => Err(format!(
            "publish CBZ without overwriting any file (destination must support hard links): {e}"
        )),
    }
}

fn bar(done: usize, total: usize, width: usize) -> String {
    let filled = if total == 0 {
        0
    } else {
        done.saturating_mul(width)
            .checked_div(total)
            .unwrap_or(0)
            .min(width)
    };
    format!("[{}{}]", "=".repeat(filled), "-".repeat(width - filled))
}

fn short(s: &str, width: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        used += if c.is_ascii() { 1 } else { 2 };
        if used > width.saturating_sub(1) {
            out.push('…');
            return out;
        }
        out.push(c);
    }
    out
}

fn term_size() -> (usize, usize) {
    let t = Command::new("stty")
        .arg("size")
        .stdin(Stdio::inherit())
        .output()
        .ok();
    let size = t.as_ref().map(|t| String::from_utf8_lossy(&t.stdout));
    let mut fields = size.as_deref().unwrap_or("").split_whitespace();
    let rows = fields.next();
    let cols = fields.next();
    let dimension = |var, measured: Option<&str>, fallback| {
        env::var(var)
            .ok()
            .as_deref()
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .or_else(|| measured?.parse().ok().filter(|&n| n > 0))
            .unwrap_or(fallback)
    };
    (dimension("COLUMNS", cols, 80), dimension("LINES", rows, 24))
}

fn human_bytes(bytes: u128) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn ratio(s: ByteStats) -> String {
    let from = human_bytes(s.before);
    let to = human_bytes(s.after);
    if s.before == 0 || s.after == 0 {
        return format!("{from} -> {to} | ratio n/a");
    }
    let scale = s.before as f64 / s.after as f64;
    let delta = 100.0 * (s.before.abs_diff(s.after) as f64 / s.before as f64);
    let change = if s.after > s.before {
        format!("{delta:.1}% larger")
    } else {
        format!("{delta:.1}% saved")
    };
    format!("{scale:.2}:1 | {change} | {from} -> {to}")
}

fn draw(
    p: &Progress,
    size: Option<(usize, usize)>,
    painted: bool,
    elapsed: Duration,
    jobs: usize,
) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let cols = size.map(|(cols, _)| cols);
    // Reserve three summary rows, one overflow row and one cursor row.
    let shown = size
        .map_or(8, |(_, rows)| rows.saturating_sub(5) / 2)
        .min(p.slots.len());
    let hidden = p.slots.len() - shown;
    if cols.is_some() && painted {
        write!(out, "\x1b[{}A", 3 + 2 * shown + usize::from(hidden > 0))?;
    }
    let mut line = |s: String| -> io::Result<()> {
        if let Some(n) = cols {
            writeln!(out, "\r\x1b[2K{}", short(&s, n.saturating_sub(1)))
        } else {
            writeln!(out, "{s}")
        }
    };
    let secs = elapsed.as_secs();
    let percent = p
        .settled()
        .saturating_mul(100)
        .checked_div(p.total)
        .unwrap_or(0);
    line(format!(
        "Total {} {}/{} {percent:>3}%  |  {} skipped, {} failed  |  {}:{:02}",
        bar(
            p.settled(),
            p.total,
            if cols.is_some_and(|n| n < 65) { 12 } else { 22 }
        ),
        p.settled(),
        p.total,
        p.skipped,
        p.failed,
        secs / 60,
        secs % 60,
    ))?;
    line(format!("{}: {}", p.set_label(), ratio(p.set_sizes())))?;
    line(if p.written == 0 {
        "Converted: waiting for the first completed archive".into()
    } else {
        format!("Converted: {}", ratio(p.archive_sizes))
    })?;
    for (i, s) in p.slots.iter().take(shown).enumerate() {
        match s {
            Some(a) if a.pages > 0 => line(format!(
                "Comic {} {} {}/{}  {:<8}  {}{}",
                i + 1,
                bar(
                    a.done,
                    a.pages,
                    if cols.is_some_and(|n| n < 65) { 10 } else { 16 }
                ),
                a.done,
                a.pages,
                a.phase,
                if a.errors > 0 {
                    format!("[{} page errors] ", a.errors)
                } else {
                    String::new()
                },
                a.label,
            ))?,
            Some(a) => line(format!("Comic {} {:<8}  {}", i + 1, a.phase, a.label))?,
            None => line(format!(
                "Comic {} idle  ({} shared page workers)",
                i + 1,
                jobs
            ))?,
        }
        let detail = match s {
            Some(a) if a.staged_zip.is_some() => {
                format!("  Staged ZIP: {}", ratio(a.staged_zip.unwrap()))
            }
            Some(a) if a.page_sizes.before > 0 => format!("  Pages: {}", ratio(a.page_sizes)),
            Some(_) => "  Pages: waiting for verified output".into(),
            None => String::new(),
        };
        line(detail)?;
    }
    if hidden > 0 {
        let active = p.slots[shown..]
            .iter()
            .filter(|slot| slot.is_some())
            .count();
        line(format!("Additional comic slots: {active}/{hidden} active"))?;
    }
    out.flush()
}

fn run_job(conf: Config) -> Res<usize> {
    let input = conf
        .input
        .canonicalize()
        .map_err(|e| format!("open input: {e}"))?;
    let output = conf.output.as_deref().map(resolve_target).transpose()?;
    if let Some(dir) = &output {
        if input.is_dir() && (dir.starts_with(&input) || input.starts_with(dir)) {
            return Err(
                "input and output directories must be separate (neither may contain the other)"
                    .into(),
            );
        }
    }
    let Gathered {
        books,
        empty,
        set_bytes,
        cached_archives,
        cached_dirs,
    } = gather(&input, output.as_deref(), conf.smaller_only, conf.resume)?;
    if cached_archives > 0 {
        let archives = if cached_archives == 1 {
            "archive"
        } else {
            "archives"
        };
        let dirs = if cached_dirs == 1 {
            "directory"
        } else {
            "directories"
        };
        println!("Resume: skipped {cached_archives} unchanged {archives} ({cached_dirs} completed {dirs}) without reopening ZIPs.");
    }
    let total = books.len();
    if total == 0 {
        if cached_archives > 0 {
            println!("No pending archives ({empty} empty files ignored).");
        } else {
            println!("No nonempty ZIP/CBZ archives found ({empty} empty files ignored).");
        }
        return Ok(0);
    }
    check_tools()?;
    let comic_slots = conf.comics.min(total);

    if let Some(dir) = &output {
        fs::create_dir_all(dir).map_err(|e| format!("create destination: {e}"))?;
    }
    let queued = Arc::new(Mutex::new(books));
    let pages = Arc::new(PagePool::default());
    let progress = Arc::new(Mutex::new(Progress {
        total,
        set_bytes,
        in_place: output.is_none(),
        slots: vec![None; comic_slots],
        ..Progress::default()
    }));
    let attempt = format!(
        "{}-{}",
        process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos()
    );
    let stage_root = output
        .as_ref()
        .map(|dir| Staging::new(dir.join(format!(".czbtoavif-work-{attempt}"))))
        .transpose()?;
    let in_place = output.is_none();
    let log_dir = output.clone().unwrap_or_else(|| {
        if input.is_dir() {
            input.clone()
        } else {
            input.parent().unwrap().to_path_buf()
        }
    });
    let publishing = Arc::new(Publishing {
        attempt: attempt.clone(),
        output,
        copy_staging: stage_root.as_ref().map(|stage| stage.0.clone()),
        smaller_only: conf.smaller_only,
        errors: ErrorLog {
            path: log_dir.join(format!("czbtoavif-errors-{attempt}.log")),
            file: Mutex::new(None),
        },
    });
    let mut encoders = Vec::new();
    for _ in 0..conf.jobs {
        let p = pages.clone();
        encoders.push(thread::spawn(move || {
            while let Some(task) = p.pull() {
                let _ = task.done.send(encode(&task));
            }
        }));
    }
    let mut runners = Vec::new();
    for slot in 0..comic_slots {
        let queue = queued.clone();
        let p = pages.clone();
        let stats = progress.clone();
        let publishing = publishing.clone();
        runners.push(thread::spawn(move || loop {
            let Some(book) = queue.lock().unwrap().pop_front() else {
                break;
            };
            stats.lock().unwrap().slots[slot] = Some(Active {
                label: book.label.clone(),
                done: 0,
                pages: 0,
                phase: "reading",
                errors: 0,
                page_sizes: ByteStats::default(),
                staged_zip: None,
            });
            let result = process_book(&book, slot, &publishing, &p, &stats);
            let resume_error = match (&book.resume, &result) {
                (
                    Some(run),
                    Ok(Completed {
                        fingerprint: Some(hash),
                        ..
                    }),
                ) => run.record(&book.src, *hash).err(),
                _ => None,
            };
            let logging_error = result.as_ref().err().and_then(|e| {
                publishing
                    .errors
                    .record(&book.src, e)
                    .err()
                    .map(|io_error| format!("{} ({io_error})\n{e}", display(&book.src)))
            });
            let mut s = stats.lock().unwrap();
            if let Some(message) = logging_error {
                s.log_failures.push(message);
            }
            if let Some(e) = resume_error {
                s.resume_warning
                    .get_or_insert_with(|| format!("{}: {e}", display(&book.src)));
            }
            s.slots[slot] = None;
            match result.map(|completed| completed.outcome) {
                Ok(Outcome::Written { old, new }) => {
                    s.written += 1;
                    s.archive_sizes.add(ByteStats::from_sizes(old, new));
                }
                Ok(Outcome::NotSmaller) => {
                    s.skipped += 1;
                    s.not_smaller += 1;
                }
                Ok(Outcome::Skipped) => s.skipped += 1,
                Err(_) => s.failed += 1,
            }
        }));
    }

    let tty = io::stdout().is_terminal() && env::var_os("TERM") != Some(OsString::from("dumb"));
    let size = tty.then(term_size).filter(|&(_, rows)| rows >= 5);
    let start = Instant::now();
    let mut last = None;
    let mut painted = false;
    let mut sound_stdout = true;
    println!(
        "{total} archives queued, {empty} empty placeholders ignored. AVIF q85, 10-bit, 4:4:4."
    );
    println!(
        "Comic concurrency: {comic_slots}. Shared page workers: {}.",
        conf.jobs
    );
    if in_place {
        println!("In-place mode: verified archives replace the originals at the same paths, without backups.");
    }
    println!(
        "Error log (created on first error): {}",
        display(&publishing.errors.path)
    );
    loop {
        let finished = runners.iter().all(thread::JoinHandle::is_finished);
        if finished
            || size.is_some()
            || last.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(10))
        {
            if sound_stdout {
                sound_stdout = draw(
                    &progress.lock().unwrap(),
                    size,
                    painted,
                    start.elapsed(),
                    conf.jobs,
                )
                .is_ok();
                painted = true;
            }
            last = Some(Instant::now());
        }
        if finished {
            break;
        }
        thread::sleep(Duration::from_millis(180));
    }
    for b in runners {
        b.join().map_err(|_| "comic coordinator panicked")?;
    }
    pages.close();
    for e in encoders {
        e.join().map_err(|_| "page worker panicked")?;
    }
    let s = progress.lock().unwrap();
    println!(
        "{} {} archives. Skipped {}. Failed {}.",
        if in_place { "Replaced" } else { "Wrote" },
        s.written,
        s.skipped,
        s.failed
    );
    if s.not_smaller > 0 {
        println!(
            "Kept {} originals because the replacements were not smaller.",
            s.not_smaller
        );
    }
    println!(
        "{} since start of run: {}",
        s.set_label(),
        ratio(s.set_sizes())
    );
    if s.written > 0 {
        println!("Converted archives only: {}", ratio(s.archive_sizes));
    }
    if s.failed > 0 {
        eprintln!(
            "Some inputs failed. Details: {}",
            display(&publishing.errors.path)
        );
    }
    for message in &s.log_failures {
        eprintln!("Could not write error log for {message}");
    }
    if let Some(message) = &s.resume_warning {
        eprintln!("Could not save resume checkpoint for {message}");
    }
    Ok(s.failed)
}

fn main() {
    let result = args().and_then(|conf| match conf {
        Some(c) => run_job(c),
        None => {
            println!("{USAGE}");
            Ok(0)
        }
    });
    match result {
        Ok(0) => {}
        Ok(_) => process::exit(1),
        Err(e) => {
            eprintln!("{e}");
            process::exit(1);
        }
    }
}
