//! Classifying and planning one archive, and extracting its pages into chunk directories.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::check::PageCheck;
use crate::names::{casefold, member_key, suffix, with_suffix};
use crate::png::is_animated;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageKind {
    Jpeg,
    Png,
}

impl ImageKind {
    fn of(name: &str) -> Option<Self> {
        match suffix(name).to_ascii_lowercase().as_str() {
            ".jpg" | ".jpeg" => Some(ImageKind::Jpeg),
            ".png" => Some(ImageKind::Png),
            _ => None,
        }
    }

    /// The extension used for the page's staged input file.
    pub fn ext(self) -> &'static str {
        match self {
            ImageKind::Jpeg => "jpg",
            ImageKind::Png => "png",
        }
    }
}

/// One page to convert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    /// Global page number within the archive, from 0, in member order.
    pub n: u32,
    pub member_index: usize,
    pub name: String,
    pub crc32: u32,
    pub size: u64,
    /// Bytes the page occupied inside the source archive (for the size statistics).
    pub compressed_size: u64,
    pub kind: ImageKind,
    /// The member name of the AVIF that replaces it.
    pub target: String,
}

impl Page {
    pub fn input_file_name(&self) -> String {
        format!("{}.{}", self.n, self.kind.ext())
    }

    pub fn output_file_name(&self) -> String {
        format!("{}.avif", self.n)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivePlan {
    pub member_count: usize,
    pub pages: Vec<Page>,
}

/// One task: a run of consecutive pages from one archive. Serialized as the task's `task.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkSpec {
    pub idx: u32,
    pub pages: Vec<Page>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
    /// At least this many eligible pages (still PNGs are counted after the animation check).
    Todo { pages: usize },
    /// No eligible pages: nothing to convert (including archives `czbtoavif` already converted).
    NoWork,
}

/// Opens an archive, refusing one whose central directory repeats a name: the reader keeps only
/// one entry per name, so a repacked copy would silently lose members.
pub(crate) fn open(path: &Path) -> Result<ZipArchive<BufReader<File>>> {
    let file = File::open(path).map_err(Error::io(format!("open {}", path.display())))?;
    let archive = ZipArchive::new(BufReader::new(file))?;
    if archive.has_duplicate_names() {
        return Err(Error::DuplicateMember(format!(
            "{} repeats a member name",
            path.display()
        )));
    }
    Ok(archive)
}

fn candidate_pages<R: Read + Seek>(archive: &ZipArchive<R>) -> Result<Vec<(usize, ImageKind)>> {
    let meta = archive.metadata();
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let entry = meta.entry(i)?;
        if entry.is_dir() {
            continue;
        }
        if let Some(kind) = ImageKind::of(&entry.name()?) {
            out.push((i, kind));
        }
    }
    Ok(out)
}

fn animated<R: Read + Seek>(archive: &mut ZipArchive<R>, index: usize) -> Result<bool> {
    let member = archive.by_index(index)?;
    let (size, name) = (member.size(), member.name()?.into_owned());
    is_animated(member, size, &name)
}

/// Reads the central directory and decides whether the archive has pages to convert. PNG
/// members are opened only when no JPEG is present, to check them for animation.
pub fn classify(path: &Path) -> Result<Classification> {
    let mut archive = open(path)?;
    let candidates = candidate_pages(&archive)?;
    if candidates.iter().any(|(_, k)| *k == ImageKind::Jpeg) {
        return Ok(Classification::Todo {
            pages: candidates.len(),
        });
    }
    let mut still = 0;
    for (i, _) in candidates {
        if !animated(&mut archive, i)? {
            still += 1;
        }
    }
    Ok(if still == 0 {
        Classification::NoWork
    } else {
        Classification::Todo { pages: still }
    })
}

/// Applies the member safety rules and names each page's target (E2.2).
pub fn plan(path: &Path) -> Result<ArchivePlan> {
    let mut archive = open(path)?;
    let meta = archive.metadata();
    let mut source_keys = HashSet::new();
    for i in 0..archive.len() {
        let entry = meta.entry(i)?;
        let name = entry.name()?;
        let key = member_key(&name, entry.external_attributes())?;
        if !source_keys.insert(key) {
            return Err(Error::DuplicateMember(name.into_owned()));
        }
    }
    let mut pages = Vec::new();
    let mut destinations = HashSet::new();
    for (index, kind) in candidate_pages(&archive)? {
        if kind == ImageKind::Png && animated(&mut archive, index)? {
            continue;
        }
        let entry = meta.entry(index)?;
        let name = entry.name()?.into_owned();
        let taken = |t: &str, dest: &HashSet<String>| {
            let key = casefold(t);
            source_keys.contains(&key) || dest.contains(&key)
        };
        let mut target = with_suffix(&name, ".avif");
        if taken(&target, &destinations) {
            target = format!("{name}.avif");
        }
        let mut sequence = 1;
        while taken(&target, &destinations) {
            sequence += 1;
            target = format!("{name}.{sequence}.avif");
        }
        destinations.insert(casefold(&target));
        pages.push(Page {
            n: pages.len() as u32,
            member_index: index,
            crc32: entry.crc32(),
            size: entry.size(),
            compressed_size: entry.compressed_size(),
            kind,
            target,
            name,
        });
    }
    Ok(ArchivePlan {
        member_count: archive.len(),
        pages,
    })
}

/// Passes a page's bytes to its file and to the header checks.
struct Watched<'a> {
    out: &'a mut File,
    check: &'a mut PageCheck,
}

impl Write for Watched<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.out.write(buf)?;
        self.check.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Writes the planned pages into `tasks_dir/<idx>/pages/<n>.<ext>` in chunks of `chunk_pages`,
/// with each chunk's `task.json`, and returns the chunks. Members are streamed, and their CRCs are
/// checked as they are read. Each page's headers are checked on the way (`check.rs`): the first
/// page the encoders would refuse fails the archive here, before any of it is encoded.
pub fn extract_chunks(
    path: &Path,
    plan: &ArchivePlan,
    chunk_pages: usize,
    tasks_dir: &Path,
) -> Result<Vec<ChunkSpec>> {
    assert!(chunk_pages > 0, "chunk_pages must be at least 1");
    let mut archive = open(path)?;
    if archive.len() != plan.member_count {
        return Err(Error::SourceChanged(format!(
            "{} members, planned {}",
            archive.len(),
            plan.member_count
        )));
    }
    let mut chunks = Vec::new();
    for (idx, pages) in plan.pages.chunks(chunk_pages).enumerate() {
        let dir = tasks_dir.join(idx.to_string());
        let pages_dir = dir.join("pages");
        std::fs::create_dir_all(&pages_dir).map_err(Error::io(format!("create {}", pages_dir.display())))?;
        for page in pages {
            let mut member = archive.by_index(page.member_index)?;
            if member.name()? != page.name || member.crc32() != page.crc32 || member.size() != page.size {
                return Err(Error::SourceChanged(format!(
                    "member {} is not {:?}",
                    page.member_index, page.name
                )));
            }
            let out_path: PathBuf = pages_dir.join(page.input_file_name());
            let mut out =
                File::create(&out_path).map_err(Error::io(format!("create {}", out_path.display())))?;
            let mut check = PageCheck::default();
            io::copy(
                &mut member,
                &mut Watched {
                    out: &mut out,
                    check: &mut check,
                },
            )
            .map_err(Error::io(format!("extract {:?}", page.name)))?;
            check
                .verdict()
                .map_err(|why| Error::BadPage(format!("Page {} {}: {why}", page.n + 1, page.name)))?;
        }
        let chunk = ChunkSpec {
            idx: idx as u32,
            pages: pages.to_vec(),
        };
        let json = serde_json::to_vec_pretty(&chunk).expect("ChunkSpec serializes");
        std::fs::write(dir.join("task.json"), json)
            .map_err(Error::io(format!("write {}/task.json", dir.display())))?;
        chunks.push(chunk);
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::tests::jpeg;
    use crate::testutil::{animated_png, still_png, write_zip};
    use zip::CompressionMethod::{Deflated, Stored};

    fn names(plan: &ArchivePlan) -> Vec<(&str, &str)> {
        plan.pages
            .iter()
            .map(|p| (p.name.as_str(), p.target.as_str()))
            .collect()
    }

    #[test]
    fn plans_pages_in_member_order_and_skips_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.cbz");
        let still = still_png();
        let anim = animated_png();
        write_zip(
            &path,
            &[
                ("ch1/", b"", Stored),
                ("ch1/001.jpg", b"jpeg-1", Deflated),
                ("ch1/002.PNG", &still, Stored),
                ("ch1/003.png", &anim, Stored),
                ("ComicInfo.xml", b"<x/>", Deflated),
                ("ch1/004.JPEG", b"jpeg-4", Stored),
                (".png", &still, Stored),
            ],
        );
        let plan = plan(&path).unwrap();
        assert_eq!(plan.member_count, 7);
        assert_eq!(
            names(&plan),
            [
                ("ch1/001.jpg", "ch1/001.avif"),
                ("ch1/002.PNG", "ch1/002.avif"),
                ("ch1/004.JPEG", "ch1/004.avif")
            ]
        );
        assert_eq!(plan.pages.iter().map(|p| p.n).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(plan.pages[0].kind, ImageKind::Jpeg);
        assert_eq!(plan.pages[1].kind, ImageKind::Png);
        assert_eq!(classify(&path).unwrap(), Classification::Todo { pages: 4 });
    }

    #[test]
    fn target_collisions_follow_czbtoavif() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.cbz");
        write_zip(
            &path,
            &[
                ("p.jpg", b"1", Stored),
                ("p.png", &still_png(), Stored),
                ("P.AVIF", b"existing", Stored),
                ("q.jpg", b"2", Stored),
                ("q.jpg.avif", b"existing", Stored),
            ],
        );
        let plan = plan(&path).unwrap();
        // p.avif collides with P.AVIF (casefolded), so p.jpg becomes p.jpg.avif; p.png's p.avif
        // also collides, so it becomes p.png.avif. q.avif is free.
        assert_eq!(
            names(&plan),
            [
                ("p.jpg", "p.jpg.avif"),
                ("p.png", "p.png.avif"),
                ("q.jpg", "q.avif")
            ]
        );

        let path2 = dir.path().join("b.cbz");
        write_zip(
            &path2,
            &[
                ("x.jpg", b"1", Stored),
                ("x.avif", b"e", Stored),
                ("x.jpg.avif", b"e", Stored),
            ],
        );
        assert_eq!(names(&plan_of(&path2)), [("x.jpg", "x.jpg.2.avif")]);
    }

    fn plan_of(p: &Path) -> ArchivePlan {
        plan(p).unwrap()
    }

    #[test]
    fn unsafe_or_duplicate_members_fail_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../evil.jpg", "a\\b.jpg", "C:/x.jpg"] {
            let path = dir.path().join("bad.cbz");
            write_zip(&path, &[("ok.jpg", b"1", Stored), (bad, b"2", Stored)]);
            assert!(matches!(plan(&path), Err(Error::UnsafeMember(_))), "{bad}");
        }
        let path = dir.path().join("dup.cbz");
        write_zip(&path, &[("Page.jpg", b"1", Stored), ("page.JPG", b"2", Stored)]);
        assert!(matches!(plan(&path), Err(Error::DuplicateMember(_))));
    }

    #[test]
    fn classification() {
        let dir = tempfile::tempdir().unwrap();
        let converted = dir.path().join("converted.cbz");
        write_zip(
            &converted,
            &[("001.avif", b"a", Stored), ("info.txt", b"t", Deflated)],
        );
        assert_eq!(classify(&converted).unwrap(), Classification::NoWork);
        let anim_only = dir.path().join("anim.cbz");
        write_zip(&anim_only, &[("001.png", &animated_png(), Stored)]);
        assert_eq!(classify(&anim_only).unwrap(), Classification::NoWork);
        let not_zip = dir.path().join("broken.cbz");
        std::fs::write(&not_zip, b"not a zip").unwrap();
        assert!(classify(&not_zip).is_err());
    }

    #[test]
    fn extracts_chunks_with_task_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.cbz");
        let still = still_png();
        let members: Vec<(String, Vec<u8>)> = (0..5)
            .map(|i| {
                (
                    format!("{i:03}.jpg"),
                    jpeg(8, 8, 3, format!("page{i}").as_bytes()),
                )
            })
            .collect();
        let mut spec: Vec<(&str, &[u8], zip::CompressionMethod)> = members
            .iter()
            .map(|(n, d)| (n.as_str(), d.as_slice(), Deflated))
            .collect();
        spec.push(("005.png", &still, Stored));
        write_zip(&path, &spec);
        let plan = plan(&path).unwrap();
        let tasks = dir.path().join("tasks");
        let chunks = extract_chunks(&path, &plan, 4, &tasks).unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].pages.len(), 4);
        assert_eq!(chunks[1].pages.iter().map(|p| p.n).collect::<Vec<_>>(), [4, 5]);
        assert_eq!(std::fs::read(tasks.join("0/pages/2.jpg")).unwrap(), members[2].1);
        assert_eq!(std::fs::read(tasks.join("1/pages/5.png")).unwrap(), still);
        let json: ChunkSpec =
            serde_json::from_slice(&std::fs::read(tasks.join("1/task.json")).unwrap()).unwrap();
        assert_eq!(json, chunks[1]);
    }

    #[test]
    fn a_page_the_encoders_would_refuse_fails_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.cbz");
        let good = jpeg(8, 8, 3, b"good");
        let cmyk = jpeg(8, 8, 4, b"cmyk");
        write_zip(
            &path,
            &[
                ("001.jpg", &good, Deflated),
                ("002.jpg", &cmyk, Deflated),
                ("003.jpg", &good, Deflated),
            ],
        );
        let plan = plan(&path).unwrap();
        let err = extract_chunks(&path, &plan, 2, &dir.path().join("tasks")).unwrap_err();
        assert!(
            matches!(&err, Error::BadPage(m) if m.starts_with("Page 2 002.jpg: a CMYK JPEG")),
            "{err}"
        );
    }
}
