//! ZIP planning, extraction, packing and verification for the comics job (plan.md E2.1–E2.5),
//! ported from `ZIP_HELPER` in `czbtoavif.rs`.
//!
//! The flow for one archive:
//! 1. [`classify`] reads only the central directory and decides whether there is any work.
//! 2. [`plan`] applies the member safety rules, finds the eligible pages and names their targets.
//! 3. [`extract_chunks`] writes the pages into task directories of N pages each.
//! 4. Workers encode each page to `<n>.avif` (in `xdis-jobs`).
//! 5. [`pack`] writes the new archive: AVIF pages STORED under their targets, every other member
//!    raw-copied unchanged. [`verify`] then re-reads the whole result.

mod check;
mod names;
mod pack;
mod plan;
mod png;

pub use names::{casefold, suffix, with_suffix};
pub use pack::{hash_file, pack, verify, ExpectedPage};
pub use plan::{classify, extract_chunks, plan, ArchivePlan, ChunkSpec, Classification, ImageKind, Page};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("{context}: {source}")]
    Io { context: String, source: std::io::Error },
    #[error("unsafe ZIP member: {0:?}")]
    UnsafeMember(String),
    #[error("duplicate ZIP member name: {0:?}")]
    DuplicateMember(String),
    #[error("{0}")]
    BrokenPng(String),
    /// A page the encoders would refuse, found from its headers while it is extracted.
    #[error("{0}")]
    BadPage(String),
    #[error("the source archive changed during processing: {0}")]
    SourceChanged(String),
    #[error("the packed archive failed verification: {0}")]
    Verify(String),
}

impl Error {
    pub(crate) fn io(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> Error {
        let context = context.into();
        move |source| Error::Io { context, source }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
pub(crate) mod testutil {
    use std::io::Write;
    use std::path::Path;

    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    /// A minimal PNG: signature, then the given chunks (type, data), then IEND.
    pub fn png(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut put = |kind: &[u8; 4], data: &[u8]| {
            out.extend((data.len() as u32).to_be_bytes());
            out.extend(kind);
            out.extend(data);
            out.extend([0, 0, 0, 0]); // CRC: never checked by the planner
        };
        for (kind, data) in chunks {
            put(kind, data);
        }
        put(b"IEND", b"");
        out
    }

    pub fn still_png() -> Vec<u8> {
        png(&[(b"IHDR", &[0; 13]), (b"IDAT", b"pixels")])
    }

    pub fn animated_png() -> Vec<u8> {
        png(&[(b"IHDR", &[0; 13]), (b"acTL", &[0; 8]), (b"IDAT", b"pixels")])
    }

    /// Writes a ZIP with the given (name, data, method) members. A name ending in '/' is a
    /// directory.
    pub fn write_zip(path: &Path, members: &[(&str, &[u8], CompressionMethod)]) {
        let mut w = ZipWriter::new(std::fs::File::create(path).unwrap());
        w.set_comment("archive comment").unwrap();
        for (name, data, method) in members {
            let opts = SimpleFileOptions::default()
                .compression_method(*method)
                .unix_permissions(0o640);
            if let Some(dir) = name.strip_suffix('/') {
                w.add_directory(dir, opts).unwrap();
            } else {
                w.start_file(*name, opts).unwrap();
                w.write_all(data).unwrap();
            }
        }
        w.finish().unwrap();
    }
}
