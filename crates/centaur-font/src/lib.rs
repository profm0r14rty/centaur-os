#![deny(missing_docs)]
//! Parser for PSF1 and PSF2 console fonts.
//!
//! The framebuffer console embeds a font with `include_bytes!` and hands the
//! bytes to [`Font::parse`]. Parsing validates every length and offset before
//! it is used, so malformed or truncated fonts produce a [`FontError`] instead
//! of a panic.
//!
//! Both formats are little-endian. PSF1 glyphs are always eight pixels wide;
//! PSF2 stores the width and height explicitly. An optional Unicode table maps
//! code points to glyph indices; this crate precomputes the ASCII subset into a
//! small table so terminal rendering does not have to scan the Unicode table
//! for every character.

#![no_std]

#[cfg(test)]
extern crate std;

/// Magic bytes at the start of a PSF1 file.
const PSF1_MAGIC: [u8; 2] = [0x36, 0x04];
/// Magic bytes at the start of a PSF2 file.
const PSF2_MAGIC: [u8; 4] = [0x72, 0xb5, 0x4a, 0x86];
/// PSF1 mode bit: the font contains 512 glyphs instead of 256.
const PSF1_512_GLYPHS: u8 = 0x01;
/// PSF1 mode bit: a Unicode table follows the glyph data.
const PSF1_UNICODE: u8 = 0x02;
/// PSF2 flag bit: a Unicode table follows the glyph data.
const PSF2_UNICODE: u32 = 0x01;
/// Marker for "this glyph has no code point" / "end of this entry".
const UNICODE_NONE: u16 = 0xFFFF;
/// Alternative entry terminator used by some PSF2 producers.
const UNICODE_END: u16 = 0xFFFE;
/// Size of the fixed PSF1 header.
const PSF1_HEADER: usize = 4;
/// Minimum size of the PSF2 header.
const PSF2_HEADER_MIN: usize = 32;

/// Errors produced while parsing a font.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontError {
    /// The input is too short to contain the format's header.
    TruncatedHeader,
    /// The magic bytes do not identify a PSF1 or PSF2 font.
    BadMagic,
    /// A header field contains an unsupported or impossible value.
    BadHeader,
    /// The glyph data extends past the end of the input.
    TruncatedGlyphData,
    /// The Unicode table is truncated or malformed.
    BadUnicodeTable,
}

/// A parsed console font borrowing its backing bytes.
#[derive(Debug)]
pub struct Font<'a> {
    kind: Kind,
    data: &'a [u8],
    glyph_count: usize,
    width: usize,
    height: usize,
    charsize: usize,
    glyph_offset: usize,
    /// Glyph index for each ASCII code point; `0xFFFF` means "not present".
    ascii_map: [u16; 128],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Psf1,
    Psf2,
}

impl<'a> Font<'a> {
    /// Parse a PSF1 or PSF2 font from `data`.
    ///
    /// # Errors
    ///
    /// Returns a [`FontError`] if the magic, header fields, glyph data, or
    /// Unicode table are invalid.
    pub fn parse(data: &'a [u8]) -> Result<Self, FontError> {
        if data.len() >= 2 && data[..2] == PSF1_MAGIC {
            Self::parse_psf1(data)
        } else if data.len() >= 4 && data[..4] == PSF2_MAGIC {
            Self::parse_psf2(data)
        } else {
            Err(FontError::BadMagic)
        }
    }

    fn parse_psf1(data: &'a [u8]) -> Result<Self, FontError> {
        if data.len() < PSF1_HEADER {
            return Err(FontError::TruncatedHeader);
        }
        let mode = data[2];
        let charsize = usize::from(data[3]);
        if charsize == 0 {
            return Err(FontError::BadHeader);
        }
        let glyph_count: usize = if mode & PSF1_512_GLYPHS != 0 {
            512
        } else {
            256
        };
        let glyph_offset = PSF1_HEADER;
        let glyph_bytes = glyph_count
            .checked_mul(charsize)
            .ok_or(FontError::BadHeader)?;
        let glyph_end = glyph_offset
            .checked_add(glyph_bytes)
            .ok_or(FontError::BadHeader)?;
        if glyph_end > data.len() {
            return Err(FontError::TruncatedGlyphData);
        }
        let mut font = Self {
            kind: Kind::Psf1,
            data,
            glyph_count,
            width: 8,
            height: charsize,
            charsize,
            glyph_offset,
            ascii_map: [UNICODE_NONE; 128],
        };
        if mode & PSF1_UNICODE != 0 {
            font.load_unicode_table(glyph_end)?;
        } else {
            font.identity_ascii_map();
        }
        Ok(font)
    }

    fn parse_psf2(data: &'a [u8]) -> Result<Self, FontError> {
        if data.len() < PSF2_HEADER_MIN {
            return Err(FontError::TruncatedHeader);
        }
        let version = read_u32(data, 4).ok_or(FontError::TruncatedHeader)?;
        let header_size = read_u32(data, 8).ok_or(FontError::TruncatedHeader)?;
        let flags = read_u32(data, 12).ok_or(FontError::TruncatedHeader)?;
        let glyph_count = read_u32(data, 16).ok_or(FontError::TruncatedHeader)? as usize;
        let charsize = read_u32(data, 20).ok_or(FontError::TruncatedHeader)? as usize;
        let height = read_u32(data, 24).ok_or(FontError::TruncatedHeader)? as usize;
        let width = read_u32(data, 28).ok_or(FontError::TruncatedHeader)? as usize;

        if version != 0 || glyph_count == 0 {
            return Err(FontError::BadHeader);
        }
        if width == 0 || height == 0 || width > 64 || height > 64 {
            return Err(FontError::BadHeader);
        }
        // Each row is `ceil(width / 8)` bytes and the declared glyph stride
        // must be large enough to hold every row.
        let bytes_per_row = width.div_ceil(8);
        let minimum_charsize = bytes_per_row
            .checked_mul(height)
            .ok_or(FontError::BadHeader)?;
        if charsize < minimum_charsize {
            return Err(FontError::BadHeader);
        }
        let glyph_offset = header_size as usize;
        if glyph_offset < PSF2_HEADER_MIN {
            return Err(FontError::BadHeader);
        }
        let glyph_bytes = glyph_count
            .checked_mul(charsize)
            .ok_or(FontError::BadHeader)?;
        let glyph_end = glyph_offset
            .checked_add(glyph_bytes)
            .ok_or(FontError::BadHeader)?;
        if glyph_end > data.len() {
            return Err(FontError::TruncatedGlyphData);
        }
        let mut font = Self {
            kind: Kind::Psf2,
            data,
            glyph_count,
            width,
            height,
            charsize,
            glyph_offset,
            ascii_map: [UNICODE_NONE; 128],
        };
        if flags & PSF2_UNICODE != 0 {
            font.load_unicode_table(glyph_end)?;
        } else {
            font.identity_ascii_map();
        }
        Ok(font)
    }

    /// Populate the ASCII map by assuming glyph index == ASCII code point.
    fn identity_ascii_map(&mut self) {
        for (code, slot) in self.ascii_map.iter_mut().enumerate() {
            if code < self.glyph_count {
                *slot = code as u16;
            }
        }
    }

    /// Scan the Unicode table and record mappings for ASCII code points.
    ///
    /// PSF1 entries are terminated by `0xFFFF`; PSF2 entries by `0xFFFE`.
    /// Some producers use either marker, so both are accepted. A leading
    /// `0xFFFF` means the glyph has no code point at all.
    fn load_unicode_table(&mut self, mut offset: usize) -> Result<(), FontError> {
        for glyph in 0..self.glyph_count {
            loop {
                let value = read_u16(self.data, offset).ok_or(FontError::BadUnicodeTable)?;
                offset += 2;
                if value == UNICODE_NONE {
                    // "No mapping" when first, otherwise an entry terminator.
                    break;
                }
                if value == UNICODE_END {
                    break;
                }
                if (value as usize) < self.ascii_map.len() {
                    self.ascii_map[value as usize] = glyph as u16;
                }
            }
        }
        Ok(())
    }

    /// Glyph cell width in pixels.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Glyph cell height in pixels.
    pub fn height(&self) -> usize {
        self.height
    }

    /// Number of glyphs in the font.
    pub fn glyph_count(&self) -> usize {
        self.glyph_count
    }

    /// Bytes per glyph row (`ceil(width / 8)`).
    pub fn stride(&self) -> usize {
        self.width.div_ceil(8)
    }

    /// Format identifier, useful for diagnostics.
    pub fn is_psf1(&self) -> bool {
        self.kind == Kind::Psf1
    }

    /// Return the raw bitmap of glyph `index`, or `None` if out of range.
    pub fn glyph(&self, index: usize) -> Option<&'a [u8]> {
        if index >= self.glyph_count {
            return None;
        }
        let start = self
            .glyph_offset
            .checked_add(index.checked_mul(self.charsize)?)?;
        let end = start.checked_add(self.charsize)?;
        self.data.get(start..end)
    }

    /// Return the glyph index used for ASCII code point `code`.
    ///
    /// Returns `None` when the code point is not present in the font.
    pub fn ascii_glyph(&self, code: u8) -> Option<usize> {
        if !code.is_ascii() {
            return None;
        }
        let glyph = self.ascii_map[usize::from(code)];
        (glyph != UNICODE_NONE).then_some(usize::from(glyph))
    }

    /// Return the best glyph index for `ch`.
    ///
    /// ASCII uses the parsed Unicode table. Non-ASCII falls back to the glyph
    /// index when it is in range (many fonts are Unicode-ordered), otherwise
    /// `None` tells the caller to draw a replacement glyph.
    pub fn glyph_index_for(&self, ch: char) -> Option<usize> {
        let code = ch as u32;
        if code < 0x80 {
            return self.ascii_glyph(code as u8);
        }
        let index = code as usize;
        (index < self.glyph_count).then_some(index)
    }
}

/// Read a little-endian `u16` at `offset`, returning `None` on truncation.
fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let bytes = data.get(offset..end)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Read a little-endian `u32` at `offset`, returning `None` on truncation.
fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes = data.get(offset..end)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::{Font, FontError};

    /// Build a minimal PSF1 font with two glyphs and an optional Unicode table.
    fn synthetic_psf1(unicode: bool) -> std::vec::Vec<u8> {
        let charsize = 2usize;
        let glyph_count = 256usize;
        let mut data = std::vec::Vec::new();
        data.extend_from_slice(&[0x36, 0x04, if unicode { 0x02 } else { 0x00 }, 2]);
        data.resize(4 + glyph_count * charsize, 0);
        // Glyph 0: a single lit pixel per row; glyph 65: two rows of 0xFF.
        data[4] = 0x80;
        data[5] = 0x40;
        data[4 + 65 * charsize] = 0xFF;
        data[4 + 65 * charsize + 1] = 0xFF;
        if unicode {
            // Glyph 0 -> 'Z', glyph 65 -> 'A', everything else unmapped.
            data.extend_from_slice(&(0x5Au16).to_le_bytes());
            data.extend_from_slice(&0xFFFFu16.to_le_bytes());
            for _ in 0..64 {
                data.extend_from_slice(&0xFFFFu16.to_le_bytes());
            }
            data.extend_from_slice(&0x41u16.to_le_bytes());
            data.extend_from_slice(&0xFFFFu16.to_le_bytes());
            for _ in 0..(glyph_count - 66) {
                data.extend_from_slice(&0xFFFFu16.to_le_bytes());
            }
        }
        data
    }

    /// Build a minimal PSF2 font.
    fn synthetic_psf2() -> std::vec::Vec<u8> {
        let mut data = std::vec::Vec::new();
        data.extend_from_slice(&[0x72, 0xb5, 0x4a, 0x86]);
        data.extend_from_slice(&0u32.to_le_bytes()); // version
        data.extend_from_slice(&32u32.to_le_bytes()); // header size
        data.extend_from_slice(&1u32.to_le_bytes()); // flags: unicode table
        data.extend_from_slice(&2u32.to_le_bytes()); // glyph count
        data.extend_from_slice(&8u32.to_le_bytes()); // bytes per glyph
        data.extend_from_slice(&8u32.to_le_bytes()); // height
        data.extend_from_slice(&8u32.to_le_bytes()); // width
        data.resize(32 + 16, 0);
        data[32] = 0xAA; // glyph 0, first row
        data[40] = 0x55; // glyph 1, first row
        data.extend_from_slice(&0x41u16.to_le_bytes()); // glyph 0 -> 'A'
        data.extend_from_slice(&0xFFFEu16.to_le_bytes());
        data.extend_from_slice(&0xFFFFu16.to_le_bytes()); // glyph 1 unmapped
        data
    }

    #[test]
    fn parses_synthetic_psf1_without_unicode() {
        let data = synthetic_psf1(false);
        let font = Font::parse(&data).expect("valid font");
        assert_eq!(font.width(), 8);
        assert_eq!(font.height(), 2);
        assert_eq!(font.glyph_count(), 256);
        assert!(font.is_psf1());
        assert_eq!(font.ascii_glyph(b'A'), Some(65));
        assert_eq!(font.glyph(0).expect("glyph 0")[0], 0x80);
        assert_eq!(font.glyph(65).expect("glyph 65")[0], 0xFF);
    }

    #[test]
    fn parses_synthetic_psf1_unicode_table() {
        let data = synthetic_psf1(true);
        let font = Font::parse(&data).expect("valid font");
        assert_eq!(font.ascii_glyph(b'A'), Some(65));
        assert_eq!(font.ascii_glyph(b'Z'), Some(0));
        assert_eq!(font.ascii_glyph(b'B'), None);
    }

    #[test]
    fn parses_synthetic_psf2() {
        let data = synthetic_psf2();
        let font = Font::parse(&data).expect("valid font");
        assert!(!font.is_psf1());
        assert_eq!(font.width(), 8);
        assert_eq!(font.height(), 8);
        assert_eq!(font.glyph_count(), 2);
        assert_eq!(font.glyph_index_for('A'), Some(0));
        assert_eq!(font.glyph(0).expect("glyph 0")[0], 0xAA);
        assert_eq!(font.glyph(1).expect("glyph 1")[0], 0x55);
    }

    #[test]
    fn rejects_bad_magic_and_truncation() {
        assert_eq!(Font::parse(&[]).unwrap_err(), FontError::BadMagic);
        assert_eq!(
            Font::parse(&[0x36, 0x04, 0x00]).unwrap_err(),
            FontError::TruncatedHeader
        );
        let mut data = synthetic_psf1(false);
        data.truncate(100);
        assert_eq!(
            Font::parse(&data).unwrap_err(),
            FontError::TruncatedGlyphData
        );
    }

    #[test]
    fn parses_embedded_terminus_font() {
        let data = include_bytes!("../../../assets/font.psf");
        let font = Font::parse(data).expect("embedded font parses");
        assert_eq!(font.width(), 8);
        assert_eq!(font.height(), 16);
        assert_eq!(font.glyph_count(), 512);
        assert_eq!(font.glyph_index_for('A'), Some(65));
        assert_eq!(font.glyph_index_for('0'), Some(48));
        let glyph = font.glyph(65).expect("glyph A");
        assert_eq!(&glyph[..4], &[0x00, 0x00, 0x3C, 0x42]);
    }
}
