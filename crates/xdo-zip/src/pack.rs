//! Packing the converted archive and verifying it (E2.5).

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};

use xxhash_rust::xxh3::Xxh3;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::plan::ArchivePlan;
use crate::{Error, Result};

/// What a packed AVIF member must contain, from the task manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedPage {
    pub target: String,
    pub size: u64,
    /// xxh3-128 as 32 lowercase hex digits.
    pub xxh3: String,
}

/// Writes `part` (which must not exist): the members of `source` in order, with each planned page
/// replaced by its AVIF, STORED under its target name and keeping the original's timestamp,
/// attributes and comment. Every other member is raw-copied with its compression, CRC and
/// metadata. The archive comment is kept. Returns the size of `part`, which is fsynced.
///
/// `avif_for` maps a page number to its encoded file.
pub fn pack(
    source: &Path,
    plan: &ArchivePlan,
    avif_for: impl Fn(u32) -> PathBuf,
    part: &Path,
) -> Result<u64> {
    let mut src = crate::plan::open(source)?;
    if src.len() != plan.member_count {
        return Err(Error::SourceChanged(format!(
            "{} members, planned {}",
            src.len(),
            plan.member_count
        )));
    }
    let by_member: HashMap<usize, &crate::Page> = plan.pages.iter().map(|p| (p.member_index, p)).collect();
    let meta = src.metadata();
    for page in &plan.pages {
        let entry = meta.entry(page.member_index)?;
        if entry.name()? != page.name || entry.crc32() != page.crc32 || entry.size() != page.size {
            return Err(Error::SourceChanged(format!(
                "member {} is not {:?}",
                page.member_index, page.name
            )));
        }
    }

    let out = File::create_new(part).map_err(Error::io(format!("create {}", part.display())))?;
    let mut writer = ZipWriter::new(BufWriter::new(out));
    writer.set_raw_comment(src.comment().into())?;
    for i in 0..src.len() {
        let member = src.by_index_raw(i)?;
        match by_member.get(&i) {
            Some(page) => {
                let avif_path = avif_for(page.n);
                let mut avif =
                    File::open(&avif_path).map_err(Error::io(format!("open {}", avif_path.display())))?;
                let avif_size = avif
                    .metadata()
                    .map_err(Error::io(format!("stat {}", avif_path.display())))?
                    .len();
                let options = member
                    .options()
                    .compression_method(CompressionMethod::Stored)
                    .large_file(avif_size >= u64::from(u32::MAX))
                    .into_full_options();
                let options = match member.comment() {
                    "" => options,
                    comment => options.with_file_comment(comment),
                };
                drop(member);
                writer.start_file(page.target.as_str(), options)?;
                io::copy(&mut avif, &mut writer)
                    .map_err(Error::io(format!("pack {}", avif_path.display())))?;
            }
            None => writer.raw_copy_file(member)?,
        }
    }
    let buffered = writer.finish()?;
    let out = buffered.into_inner().map_err(|e| Error::Io {
        context: "flush part".into(),
        source: e.into_error(),
    })?;
    out.sync_all()
        .map_err(Error::io(format!("fsync {}", part.display())))?;
    Ok(out
        .metadata()
        .map_err(Error::io(format!("stat {}", part.display())))?
        .len())
}

/// Re-reads all of `part`: the member count must equal the source's, every member's CRC must
/// verify, and each expected AVIF member must appear exactly once with its manifest size and hash.
pub fn verify(part: &Path, source_member_count: usize, expected: &[ExpectedPage]) -> Result<()> {
    let file = File::open(part).map_err(Error::io(format!("open {}", part.display())))?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;
    if archive.len() != source_member_count {
        return Err(Error::Verify(format!(
            "{} members, expected {source_member_count}",
            archive.len()
        )));
    }
    let mut wanted: HashMap<&str, &ExpectedPage> = expected.iter().map(|e| (e.target.as_str(), e)).collect();
    let mut buf = vec![0u8; 1 << 20];
    for i in 0..archive.len() {
        let mut member = archive.by_index(i)?;
        let name = member.name()?.into_owned();
        let expect = wanted.remove(name.as_str());
        let mut hasher = Xxh3::new();
        let mut size = 0u64;
        loop {
            // The zip reader checks the CRC when it reaches the end of the member.
            let n = member
                .read(&mut buf)
                .map_err(|e| Error::Verify(format!("{name:?}: {e}")))?;
            if n == 0 {
                break;
            }
            size += n as u64;
            if expect.is_some() {
                hasher.update(&buf[..n]);
            }
        }
        if let Some(e) = expect {
            let hash = format!("{:032x}", hasher.digest128());
            if size != e.size || hash != e.xxh3 {
                return Err(Error::Verify(format!("{name:?} does not match its encoded page")));
            }
        }
    }
    if let Some(missing) = wanted.keys().next() {
        return Err(Error::Verify(format!("{missing:?} is missing")));
    }
    Ok(())
}

/// xxh3-128 of a file, as 32 lowercase hex digits.
pub fn hash_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Xxh3::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((size, format!("{:032x}", hasher.digest128())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::plan;
    use crate::testutil::write_zip;
    use zip::CompressionMethod::{Deflated, Stored};

    struct Fixture {
        dir: tempfile::TempDir,
        source: PathBuf,
        plan: ArchivePlan,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.cbz");
        write_zip(
            &source,
            &[
                ("ch/", b"", Stored),
                ("ch/001.jpg", b"jpeg-one", Deflated),
                ("ComicInfo.xml", b"<ComicInfo/>", Deflated),
                ("ch/002.jpg", b"jpeg-two", Stored),
            ],
        );
        let plan = plan(&source).unwrap();
        for p in &plan.pages {
            std::fs::write(dir.path().join(p.output_file_name()), format!("AVIF{}", p.n)).unwrap();
        }
        Fixture { dir, source, plan }
    }

    fn expected(f: &Fixture) -> Vec<ExpectedPage> {
        f.plan
            .pages
            .iter()
            .map(|p| {
                let (size, xxh3) = hash_file(&f.dir.path().join(p.output_file_name())).unwrap();
                ExpectedPage {
                    target: p.target.clone(),
                    size,
                    xxh3,
                }
            })
            .collect()
    }

    #[test]
    fn packs_avif_pages_and_raw_copies_the_rest() {
        let f = fixture();
        let part = f.dir.path().join("part");
        let size = pack(
            &f.source,
            &f.plan,
            |n| f.dir.path().join(format!("{n}.avif")),
            &part,
        )
        .unwrap();
        assert_eq!(size, std::fs::metadata(&part).unwrap().len());
        verify(&part, f.plan.member_count, &expected(&f)).unwrap();

        let mut out = ZipArchive::new(File::open(&part).unwrap()).unwrap();
        assert_eq!(out.comment(), b"archive comment");
        let names: Vec<String> = out.file_names().map(|n| n.unwrap().into_owned()).collect();
        assert_eq!(names, ["ch/", "ch/001.avif", "ComicInfo.xml", "ch/002.avif"]);
        let page = out.by_name("ch/001.avif").unwrap();
        assert_eq!(page.compression(), Stored);
        assert_eq!(page.unix_mode().map(|m| m & 0o777), Some(0o640));
        drop(page);
        let xml = out.by_name("ComicInfo.xml").unwrap();
        assert_eq!(
            xml.compression(),
            Deflated,
            "raw copy keeps the original compression"
        );
        drop(xml);
        let mut text = String::new();
        out.by_name("ComicInfo.xml")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "<ComicInfo/>");
    }

    #[test]
    fn refuses_an_archive_that_repeats_a_name() {
        // The reader keeps one entry per name, so a raw copy would drop the other.
        let f = fixture();
        let bytes = std::fs::read(&f.source).unwrap();
        let mut raw = bytes.clone();
        for at in (0..raw.len() - 10).filter(|&i| &bytes[i..i + 10] == b"ch/002.jpg") {
            raw[at..at + 10].copy_from_slice(b"ch/001.jpg");
        }
        std::fs::write(&f.source, raw).unwrap();
        let part = f.dir.path().join("part");
        assert!(matches!(
            pack(
                &f.source,
                &f.plan,
                |n| f.dir.path().join(format!("{n}.avif")),
                &part
            ),
            Err(Error::DuplicateMember(_))
        ));
        assert!(matches!(plan(&f.source), Err(Error::DuplicateMember(_))));
    }

    #[test]
    fn refuses_to_overwrite_a_part() {
        let f = fixture();
        let part = f.dir.path().join("part");
        std::fs::write(&part, b"x").unwrap();
        assert!(pack(
            &f.source,
            &f.plan,
            |n| f.dir.path().join(format!("{n}.avif")),
            &part
        )
        .is_err());
    }

    #[test]
    fn detects_a_changed_source() {
        let f = fixture();
        write_zip(
            &f.source,
            &[("ch/", b"", Stored), ("ch/001.jpg", b"different", Stored)],
        );
        let part = f.dir.path().join("part");
        assert!(matches!(
            pack(
                &f.source,
                &f.plan,
                |n| f.dir.path().join(format!("{n}.avif")),
                &part
            ),
            Err(Error::SourceChanged(_))
        ));
    }

    #[test]
    fn verify_catches_wrong_contents_and_counts() {
        let f = fixture();
        let part = f.dir.path().join("part");
        pack(
            &f.source,
            &f.plan,
            |n| f.dir.path().join(format!("{n}.avif")),
            &part,
        )
        .unwrap();
        let mut bad = expected(&f);
        bad[0].xxh3 = "0".repeat(32);
        assert!(matches!(
            verify(&part, f.plan.member_count, &bad),
            Err(Error::Verify(_))
        ));
        assert!(matches!(
            verify(&part, f.plan.member_count + 1, &expected(&f)),
            Err(Error::Verify(_))
        ));
        let mut missing = expected(&f);
        missing.push(ExpectedPage {
            target: "nope.avif".into(),
            size: 1,
            xxh3: "0".repeat(32),
        });
        assert!(matches!(
            verify(&part, f.plan.member_count, &missing),
            Err(Error::Verify(_))
        ));
        // A flipped byte inside a member fails its CRC.
        let mut bytes = std::fs::read(&part).unwrap();
        let at = bytes.windows(5).position(|w| w == b"AVIF0").unwrap();
        bytes[at] ^= 0xff;
        std::fs::write(&part, bytes).unwrap();
        assert!(verify(&part, f.plan.member_count, &expected(&f)).is_err());
    }
}
