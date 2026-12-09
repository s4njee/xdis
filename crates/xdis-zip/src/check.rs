//! Header checks on each page as it is extracted, so that an archive with a page the encoders
//! cannot read fails at planning, before any of it is encoded (plan.md step 10). One bad page fails
//! the whole archive, as in czbtoavif; finding it after thousands of other pages were encoded
//! wasted that work and left the machines idle while the next archives were planned.
//!
//! Only what the Dekai run showed to fail is refused, from the headers alone:
//! - not a JPEG or PNG at all (a GIF named `.jpg`): avifenc's "Unrecognized file format";
//! - a CMYK (4-component) JPEG: libjpeg's "Unsupported color conversion request";
//! - a second SOI marker before EOI (a JPEG cut short and another started in the same member):
//!   "Invalid JPEG file structure: two SOI markers";
//! - a PNG whose first chunk is not IHDR (an `iCCP` first): libpng's "iCCP: missing IHDR";
//! - a PNG that ends before its IEND chunk: libpng's "Read Error";
//! - a page larger than libavif decodes by default: avifdec's "BMFF parsing failed" when the
//!   result is verified.
//!
//! Both formats are followed as a stream of segments (JPEG markers, PNG chunks), skipping their
//! data, so large headers cost nothing: CMYK pages here carry ICC profiles of 500 KiB and more.
//! Damage inside compressed image data (libpng's "bad adaptive filter value"), and XMP avifenc
//! cannot parse, need the page decoded and are still found by the encoder.

const HEAD: usize = 64;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// libavif's default `imageDimensionLimit` and `imageSizeLimit`, which avifdec applies.
const MAX_SIDE: u64 = 32768;
const MAX_PIXELS: u64 = 16384 * 16384;

/// Watches a page's bytes as they are written out.
#[derive(Default)]
pub(crate) struct PageCheck {
    head: Vec<u8>,
    png: PngChunks,
    jpeg: JpegMarkers,
}

impl PageCheck {
    pub(crate) fn update(&mut self, data: &[u8]) {
        let room = HEAD.saturating_sub(self.head.len());
        self.head.extend_from_slice(&data[..room.min(data.len())]);
        self.png.feed(data);
        self.jpeg.feed(data);
    }

    /// Why the encoders would refuse this page, if its headers say so.
    pub(crate) fn verdict(&self) -> Result<(), String> {
        let head = &self.head;
        if head.starts_with(PNG_SIGNATURE) {
            self.png_verdict()
        } else if head.starts_with(&[0xFF, 0xD8]) {
            self.jpeg.verdict.clone().unwrap_or(Ok(()))
        } else {
            Err(format!("not a JPEG or PNG ({})", sniff(head)))
        }
    }

    fn png_verdict(&self) -> Result<(), String> {
        match self.png.first {
            Some(t) if &t == b"IHDR" => {}
            Some(t) => {
                return Err(format!(
                    "the first PNG chunk is {}, not IHDR",
                    String::from_utf8_lossy(&t)
                ))
            }
            None => return Err("truncated PNG: no chunks".into()),
        }
        if self.head.len() >= 24 {
            let w = u32::from_be_bytes(self.head[16..20].try_into().unwrap());
            let h = u32::from_be_bytes(self.head[20..24].try_into().unwrap());
            dimensions(w.into(), h.into())?;
        }
        if !self.png.iend {
            return Err("truncated PNG: it ends before its IEND chunk".into());
        }
        Ok(())
    }
}

/// Follows a PNG's chunk headers through the stream: which chunk comes first, and whether IEND is
/// reached before the member ends.
#[derive(Default)]
struct PngChunks {
    pos: u64,
    next: u64,
    header: Vec<u8>,
    first: Option<[u8; 4]>,
    iend: bool,
}

impl PngChunks {
    fn feed(&mut self, data: &[u8]) {
        let start = self.pos;
        self.pos += data.len() as u64;
        if self.next == 0 {
            self.next = 8; // after the signature
        }
        while !self.iend {
            let want = self.next + self.header.len() as u64;
            if want >= self.pos {
                return;
            }
            let i = (want - start) as usize;
            let take = (8 - self.header.len()).min(data.len() - i);
            self.header.extend_from_slice(&data[i..i + take]);
            if self.header.len() < 8 {
                return;
            }
            let len = u64::from(u32::from_be_bytes(self.header[..4].try_into().unwrap()));
            let kind: [u8; 4] = self.header[4..].try_into().unwrap();
            self.first.get_or_insert(kind);
            self.iend = &kind == b"IEND";
            self.next += 12 + len; // length, type, data, CRC
            self.header.clear();
        }
    }
}

/// Follows a JPEG's markers through the stream, skipping segment data and entropy-coded data,
/// until it has a verdict: the frame header's, or a second SOI before EOI. A stream that ends
/// undecided is left to the encoder.
#[derive(Default)]
struct JpegMarkers {
    started: bool,
    skip: u64,
    phase: Phase,
    marker: u8,
    len: u16,
    buf: Vec<u8>,
    frame_seen: bool,
    verdict: Option<Result<(), String>>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Phase {
    /// Looking for the next 0xFF (between segments, or in entropy-coded data).
    #[default]
    Seek,
    /// After 0xFF: fill bytes, then the marker.
    Marker,
    /// The segment's two length bytes.
    Length,
    /// The first six bytes of a frame header: precision, height, width, components.
    Frame,
}

impl JpegMarkers {
    fn feed(&mut self, data: &[u8]) {
        let mut i = 0;
        if !self.started {
            self.started = true;
            self.skip = 2; // SOI
        }
        while i < data.len() && self.verdict.is_none() {
            if self.skip > 0 {
                let n = self.skip.min((data.len() - i) as u64);
                i += n as usize;
                self.skip -= n;
                continue;
            }
            if self.phase == Phase::Seek {
                match data[i..].iter().position(|&b| b == 0xFF) {
                    Some(at) => {
                        i += at + 1;
                        self.phase = Phase::Marker;
                    }
                    None => return,
                }
                continue;
            }
            let b = data[i];
            i += 1;
            match self.phase {
                Phase::Seek => unreachable!(),
                Phase::Marker => match b {
                    0xFF => {}
                    // A stuffed 0xFF in entropy-coded data, a restart marker, or TEM.
                    0x00 | 0x01 | 0xD0..=0xD7 => self.phase = Phase::Seek,
                    0xD8 => self.verdict = Some(Err("invalid JPEG: two SOI markers".into())),
                    // EOI: anything after it is ignored, as libjpeg ignores it.
                    0xD9 if self.frame_seen => self.verdict = Some(Ok(())),
                    0xD9 => self.verdict = Some(Err("invalid JPEG: it ends before any image".into())),
                    0xDA if !self.frame_seen => {
                        self.verdict = Some(Err("invalid JPEG: image data before the frame header".into()))
                    }
                    m => {
                        self.marker = m;
                        self.buf.clear();
                        self.phase = Phase::Length;
                    }
                },
                Phase::Length => {
                    self.buf.push(b);
                    if self.buf.len() < 2 {
                        continue;
                    }
                    let len = u16::from_be_bytes([self.buf[0], self.buf[1]]);
                    if len < 2 {
                        let m = self.marker;
                        self.verdict = Some(Err(format!("invalid JPEG: marker {m:#04X} has length {len}")));
                    } else if is_frame_header(self.marker) && !self.frame_seen && len >= 8 {
                        self.len = len;
                        self.buf.clear();
                        self.phase = Phase::Frame;
                    } else {
                        self.skip = u64::from(len) - 2;
                        self.phase = Phase::Seek;
                    }
                }
                Phase::Frame => {
                    self.buf.push(b);
                    if self.buf.len() < 6 {
                        continue;
                    }
                    let sof = &self.buf;
                    let h = u16::from_be_bytes([sof[1], sof[2]]);
                    let w = u16::from_be_bytes([sof[3], sof[4]]);
                    self.frame_seen = true;
                    let verdict = if sof[5] == 4 {
                        Err("a CMYK JPEG, which avifenc cannot convert (\"Unsupported color \
                             conversion request\")"
                            .into())
                    } else {
                        dimensions(w.into(), h.into())
                    };
                    if verdict.is_err() {
                        self.verdict = Some(verdict);
                    }
                    self.skip = u64::from(self.len) - 8;
                    self.phase = Phase::Seek;
                }
            }
        }
    }
}

/// SOF0-SOF15, leaving out DHT (C4), JPG (C8) and DAC (CC).
fn is_frame_header(marker: u8) -> bool {
    matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC)
}

fn dimensions(w: u64, h: u64) -> Result<(), String> {
    if w > MAX_SIDE || h > MAX_SIDE || w * h > MAX_PIXELS {
        return Err(format!(
            "{w}x{h} is larger than libavif decodes ({MAX_SIDE} a side and 16384x16384 in all), \
             so the result could not be verified"
        ));
    }
    Ok(())
}

fn sniff(head: &[u8]) -> String {
    let what = if head.is_empty() {
        "empty"
    } else if head.starts_with(b"GIF8") {
        "a GIF"
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        "a WebP"
    } else if head.starts_with(b"BM") {
        "a BMP"
    } else if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") {
        "a TIFF"
    } else if head.get(4..12).is_some_and(|b| b.starts_with(b"ftyp")) {
        "an ISO media file (AVIF, HEIF or video)"
    } else if head.starts_with(b"<") || head.starts_with(b"\xEF\xBB\xBF<") {
        "HTML or XML"
    } else {
        let hex: Vec<String> = head.iter().take(8).map(|b| format!("{b:02x}")).collect();
        return format!("it starts with {}", hex.join(" "));
    };
    format!("it is {what}")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testutil::png;

    /// A JPEG header with a frame of `w`x`h` and `components`, then `body`.
    pub(crate) fn jpeg(w: u16, h: u16, components: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, b'J', b'F'];
        let sof_len = 8 + 3 * u16::from(components);
        out.extend([0xFF, 0xC0]);
        out.extend(sof_len.to_be_bytes());
        out.push(8);
        out.extend(h.to_be_bytes());
        out.extend(w.to_be_bytes());
        out.push(components);
        for c in 0..components {
            out.extend([c + 1, 0x11, 0]);
        }
        out.extend([0xFF, 0xDA, 0, 2]);
        out.extend(body);
        out.extend([0xFF, 0xD9]);
        out
    }

    fn check(bytes: &[u8]) -> Result<(), String> {
        let mut c = PageCheck::default();
        // Fed in small pieces, as a stream is.
        for piece in bytes.chunks(5) {
            c.update(piece);
        }
        c.verdict()
    }

    fn ihdr(w: u32, h: u32) -> Vec<u8> {
        let mut d = w.to_be_bytes().to_vec();
        d.extend(h.to_be_bytes());
        d.extend([8, 2, 0, 0, 0]);
        d
    }

    #[test]
    fn readable_pages_pass() {
        assert_eq!(check(&jpeg(800, 1200, 3, b"scan")), Ok(()));
        assert_eq!(check(&jpeg(800, 1200, 1, b"gray")), Ok(()));
        assert_eq!(check(&jpeg(720, 32768, 3, b"tall")), Ok(()));
        let ok = png(&[(b"IHDR", &ihdr(800, 1200)[..]), (b"IDAT", b"x"), (b"IEND", b"")]);
        assert_eq!(check(&ok), Ok(()));
        // Trailing bytes after IEND are ignored by libpng.
        let mut trailing = ok.clone();
        trailing.extend(b"junk");
        assert_eq!(check(&trailing), Ok(()));
        // A PNG named .jpg is read by its content.
        assert_eq!(check(&ok), Ok(()));
    }

    #[test]
    fn unreadable_pages_are_refused_with_the_reason() {
        let err = |b: &[u8]| check(b).unwrap_err();
        assert!(err(b"GIF89a....").contains("it is a GIF"));
        assert!(err(b"").contains("empty"));
        assert!(err(b"\x00\x01\x02").contains("starts with 00 01 02"));
        assert!(err(&jpeg(800, 1200, 4, b"cmyk")).contains("CMYK"));
        assert!(err(&jpeg(720, 40229, 3, b"tall")).contains("720x40229"));
        assert!(err(&jpeg(20000, 20000, 3, b"big")).contains("20000x20000"));
        let mut two_soi = vec![0xFF, 0xD8];
        two_soi.extend(jpeg(10, 10, 3, b""));
        assert!(err(&two_soi).contains("two SOI"));
        // A scan cut short, and another JPEG started in the same member.
        let mut cut = jpeg(10, 10, 3, b"scan\xFF\x00data");
        cut.truncate(cut.len() - 2);
        cut.extend(jpeg(10, 10, 3, b"more"));
        assert!(err(&cut).contains("two SOI"));
        assert!(err(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]).contains("before the frame header"));

        let iccp_first = png(&[(b"iCCP", b"p"), (b"IHDR", &ihdr(8, 8)[..]), (b"IEND", b"")]);
        assert!(err(&iccp_first).contains("first PNG chunk is iCCP"));
        let whole = png(&[(b"IHDR", &ihdr(8, 8)[..]), (b"IDAT", &[7; 100]), (b"IEND", b"")]);
        assert!(err(&whole[..60]).contains("truncated PNG"));
        let huge = png(&[(b"IHDR", &ihdr(800, 50000)[..]), (b"IEND", b"")]);
        assert!(err(&huge).contains("800x50000"));
    }

    #[test]
    fn large_headers_and_trailing_data_do_not_hide_the_frame() {
        // A CMYK frame after 600 KiB of ICC profile segments, as real CMYK pages have.
        let mut page = vec![0xFF, 0xD8];
        for _ in 0..10 {
            page.extend([0xFF, 0xE2, 0xFF, 0xFF]);
            page.extend(vec![0xFFu8; 0xFFFD]);
        }
        page.extend(&jpeg(10, 10, 4, b"")[2..]);
        assert!(check(&page).unwrap_err().contains("CMYK"));
        // Restart markers, stuffed bytes and a progressive JPEG's later tables are entropy-coded
        // data, not a second image; after EOI, even another JPEG (a thumbnail) is ignored.
        let mut fine = jpeg(10, 10, 3, b"a\xFF\x00b\xFF\xD0c\xFF\xC4\x00\x03xd");
        fine.extend(jpeg(10, 10, 4, b"thumb"));
        assert_eq!(check(&fine), Ok(()));
    }
}
