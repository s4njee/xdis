//! Animated PNG detection: an `acTL` chunk before the first `IDAT` or `IEND` (E2.2).

use std::io::{self, Read};

use crate::{Error, Result};

const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Reads chunk headers from a PNG stream of `size` bytes until it can decide. Chunk lengths are
/// checked against the member size, so a malformed PNG cannot make this read past its member.
pub(crate) fn is_animated(mut stream: impl Read, size: u64, name: &str) -> Result<bool> {
    let mut read = 0u64;
    let mut sig = [0u8; 8];
    if read_full(&mut stream, &mut sig)? != 8 || &sig != SIGNATURE {
        return Err(Error::BrokenPng(format!("broken PNG signature: {name:?}")));
    }
    read += 8;
    loop {
        let mut header = [0u8; 8];
        if read_full(&mut stream, &mut header)? != 8 {
            return Err(Error::BrokenPng(format!("truncated PNG headers: {name:?}")));
        }
        read += 8;
        let len = u64::from(u32::from_be_bytes(header[..4].try_into().unwrap()));
        match &header[4..] {
            b"acTL" => return Ok(true),
            b"IDAT" | b"IEND" => return Ok(false),
            _ => {}
        }
        let skip = len + 4; // data plus CRC
        if skip > size.saturating_sub(read) {
            return Err(Error::BrokenPng(format!("invalid PNG chunk: {name:?}")));
        }
        let skipped = io::copy(&mut (&mut stream).take(skip), &mut io::sink())
            .map_err(Error::io(format!("read PNG {name:?}")))?;
        if skipped != skip {
            return Err(Error::BrokenPng(format!("truncated PNG chunk: {name:?}")));
        }
        read += skip;
    }
}

fn read_full(stream: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(Error::Io {
                    context: "read PNG header".into(),
                    source: e,
                })
            }
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{animated_png, png, still_png};

    fn check(bytes: &[u8]) -> Result<bool> {
        is_animated(bytes, bytes.len() as u64, "t.png")
    }

    #[test]
    fn detects_animation_before_image_data() {
        assert!(!check(&still_png()).unwrap());
        assert!(check(&animated_png()).unwrap());
        // acTL after IDAT does not count.
        assert!(!check(&png(&[(b"IHDR", &[0; 13]), (b"IDAT", b"x"), (b"acTL", &[0; 8])])).unwrap());
    }

    #[test]
    fn malformed_pngs_are_errors() {
        assert!(matches!(check(b"GIF89a.."), Err(Error::BrokenPng(_))));
        let mut truncated = still_png();
        truncated.truncate(12);
        assert!(matches!(check(&truncated), Err(Error::BrokenPng(_))));
        // A chunk that claims to be longer than the member.
        let mut huge = b"\x89PNG\r\n\x1a\n".to_vec();
        huge.extend(0x7fff_ffffu32.to_be_bytes());
        huge.extend(b"tEXt");
        assert!(matches!(check(&huge), Err(Error::BrokenPng(_))));
    }
}
