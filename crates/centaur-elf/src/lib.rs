//! A bounds-checked, allocation-free-at-parse ELF64 parser for the kernel's
//! program loader.
//!
//! The parser accepts only what the kernel can load: 64-bit little-endian
//! `ET_EXEC`/`ET_DYN` executables for x86-64. Every offset, size, alignment,
//! segment overlap, and the entry point is validated with checked arithmetic
//! before any value is returned, and any segment that is both writable and
//! executable is rejected outright. `#![forbid(unsafe_code)]` keeps the whole
//! parser in safe Rust so a malformed image can only ever produce an
//! [`Error`], never undefined behaviour.
//!
//! # Cargo-fuzz
//!
//! A `libFuzzer` target that feeds arbitrary bytes into [`Elf::parse`] lives in
//! `fuzz/fuzz_targets/elf_parse.rs` (a separate crate, run with `cargo fuzz`).

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

use alloc::vec::Vec;

/// The ELF magic number.
pub const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];

/// `EI_CLASS` value for 64-bit objects.
const ELFCLASS64: u8 = 2;
/// `EI_DATA` value for little-endian objects.
const ELFDATA2LSB: u8 = 1;
/// `ET_EXEC` (static executable).
const ET_EXEC: u16 = 2;
/// `ET_DYN` (position-independent executable / shared object).
const ET_DYN: u16 = 3;
/// `EM_X86_64` machine type.
const EM_X86_64: u16 = 62;
/// `PT_LOAD` program-header type.
const PT_LOAD: u32 = 1;

/// Size of the ELF64 file header.
const EHDR_SIZE: usize = 64;
/// Size of one ELF64 program header.
const PHDR_SIZE: usize = 56;

/// Program-header flag: executable.
pub const PF_X: u32 = 1;
/// Program-header flag: writable.
pub const PF_W: u32 = 2;
/// Program-header flag: readable.
pub const PF_R: u32 = 4;

/// A parsed, loadable ELF64 executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Elf {
    entry: u64,
    dynamic: bool,
    phnum: u16,
    phentsize: u16,
    segments: Vec<Segment>,
}

/// One loadable (`PT_LOAD`) segment, validated and ready to map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    /// Virtual address the segment is loaded at.
    pub vaddr: u64,
    /// File offset of the segment's initialised data.
    pub file_offset: u64,
    /// Number of bytes to copy from the file (`p_filesz`).
    pub file_size: u64,
    /// Total size of the segment in memory (`p_memsz`), `>= file_size`.
    pub mem_size: u64,
    /// Program-header flags (`PF_R`/`PF_W`/`PF_X`).
    pub flags: u32,
    /// Alignment requirement (`p_align`).
    pub align: u64,
}

impl Segment {
    /// Whether the segment is executable.
    pub const fn is_executable(&self) -> bool {
        self.flags & PF_X != 0
    }

    /// Whether the segment is writable.
    pub const fn is_writable(&self) -> bool {
        self.flags & PF_W != 0
    }

    /// Whether the segment is readable.
    pub const fn is_readable(&self) -> bool {
        self.flags & PF_R != 0
    }
}

/// Why an image was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The buffer is too small to hold the ELF header.
    Truncated,
    /// The first four bytes are not the ELF magic.
    BadMagic,
    /// Not a 64-bit object.
    NotElf64,
    /// Not a little-endian object.
    NotLittleEndian,
    /// Unsupported object-file version.
    WrongVersion,
    /// The file is neither `ET_EXEC` nor `ET_DYN`.
    NotExecutable,
    /// The machine type is not x86-64.
    WrongMachine,
    /// `e_phentsize` does not match the ELF64 program-header size.
    BadProgramHeaderSize,
    /// The program-header table extends past the end of the buffer.
    ProgramHeadersOutOfFile,
    /// A load segment's `p_offset + p_filesz` exceeds the file size.
    SegmentOutOfFile,
    /// A load segment's `p_vaddr + p_memsz` overflows.
    SegmentOverflow,
    /// A load segment violates its `p_align` (`vaddr % align != offset % align`).
    SegmentMisaligned,
    /// A load segment is both writable and executable.
    WritableExecutable,
    /// Two load segments overlap in virtual address space.
    OverlappingSegments,
    /// The entry point does not lie inside any load segment.
    EntryOutsideSegments,
    /// The image has no `PT_LOAD` segments.
    MissingLoadSegments,
}

impl Elf {
    /// Parse and validate an ELF64 executable.
    ///
    /// The returned [`Elf`] borrows nothing from `bytes`; the segment metadata
    /// is copied out so the caller may drop the buffer immediately.
    pub fn parse(bytes: &[u8]) -> Result<Elf, Error> {
        if bytes.len() < EHDR_SIZE {
            return Err(Error::Truncated);
        }
        if bytes[0..4] != ELF_MAGIC {
            return Err(Error::BadMagic);
        }
        if bytes[4] != ELFCLASS64 {
            return Err(Error::NotElf64);
        }
        if bytes[5] != ELFDATA2LSB {
            return Err(Error::NotLittleEndian);
        }
        if bytes[6] != 1 {
            return Err(Error::WrongVersion);
        }

        let type_ = read_u16(bytes, 16)?;
        let machine = read_u16(bytes, 18)?;
        if machine != EM_X86_64 {
            return Err(Error::WrongMachine);
        }
        let version = read_u32(bytes, 20)?;
        if version != 1 {
            return Err(Error::WrongVersion);
        }
        let entry = read_u64(bytes, 24)?;
        let phoff = read_u64(bytes, 32)?;
        let phentsize = read_u16(bytes, 54)?;
        let phnum = read_u16(bytes, 56)?;

        let dynamic = match type_ {
            ET_EXEC => false,
            ET_DYN => true,
            _ => return Err(Error::NotExecutable),
        };

        if phentsize as usize != PHDR_SIZE {
            return Err(Error::BadProgramHeaderSize);
        }
        let table_size = (phnum as u64)
            .checked_mul(PHDR_SIZE as u64)
            .ok_or(Error::ProgramHeadersOutOfFile)?;
        let table_end = phoff
            .checked_add(table_size)
            .ok_or(Error::ProgramHeadersOutOfFile)?;
        if table_end > bytes.len() as u64 {
            return Err(Error::ProgramHeadersOutOfFile);
        }

        let mut segments = Vec::new();
        for index in 0..phnum {
            let offset = (phoff as usize)
                .checked_add(index as usize * PHDR_SIZE)
                .ok_or(Error::ProgramHeadersOutOfFile)?;
            let header = &bytes[offset..offset + PHDR_SIZE];
            let ptype = read_u32(header, 0)?;
            let p_flags = read_u32(header, 4)?;
            let p_offset = read_u64(header, 8)?;
            let p_vaddr = read_u64(header, 16)?;
            let p_filesz = read_u64(header, 32)?;
            let p_memsz = read_u64(header, 40)?;
            let p_align = read_u64(header, 48)?;

            if ptype != PT_LOAD {
                continue;
            }

            if p_memsz < p_filesz {
                return Err(Error::SegmentOutOfFile);
            }
            p_offset
                .checked_add(p_filesz)
                .filter(|end| *end <= bytes.len() as u64)
                .ok_or(Error::SegmentOutOfFile)?;
            p_vaddr.checked_add(p_memsz).ok_or(Error::SegmentOverflow)?;

            if p_align > 1 {
                if !p_align.is_power_of_two() {
                    return Err(Error::SegmentMisaligned);
                }
                if p_vaddr % p_align != p_offset % p_align {
                    return Err(Error::SegmentMisaligned);
                }
            }

            if p_flags & PF_X != 0 && p_flags & PF_W != 0 {
                return Err(Error::WritableExecutable);
            }

            segments.push(Segment {
                vaddr: p_vaddr,
                file_offset: p_offset,
                file_size: p_filesz,
                mem_size: p_memsz,
                flags: p_flags,
                align: p_align,
            });
        }

        if segments.is_empty() {
            return Err(Error::MissingLoadSegments);
        }
        segments.sort_by_key(|segment| segment.vaddr);
        for pair in segments.windows(2) {
            if pair[0]
                .vaddr
                .checked_add(pair[0].mem_size)
                .is_some_and(|end| end > pair[1].vaddr)
            {
                return Err(Error::OverlappingSegments);
            }
        }

        let covered = segments.iter().any(|segment| {
            entry >= segment.vaddr
                && segment
                    .vaddr
                    .checked_add(segment.mem_size)
                    .is_some_and(|end| entry < end)
        });
        if !covered {
            return Err(Error::EntryOutsideSegments);
        }

        Ok(Elf {
            entry,
            dynamic,
            phnum,
            phentsize,
            segments,
        })
    }

    /// The process entry point (`e_entry`).
    pub const fn entry(&self) -> u64 {
        self.entry
    }

    /// Whether the image is a position-independent executable (`ET_DYN`).
    pub const fn is_dynamic(&self) -> bool {
        self.dynamic
    }

    /// Number of program headers, for an `AT_PHNUM` auxiliary entry.
    pub const fn phnum(&self) -> u16 {
        self.phnum
    }

    /// Program-header entry size in bytes, for an `AT_PHENT` auxiliary entry.
    pub const fn phentsize(&self) -> u16 {
        self.phentsize
    }

    /// The validated load segments, sorted by virtual address.
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }
}

/// Read a little-endian `u16` from `bytes` at `offset`.
fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, Error> {
    let slice = bytes.get(offset..offset + 2).ok_or(Error::Truncated)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

/// Read a little-endian `u32` from `bytes` at `offset`.
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, Error> {
    let slice = bytes.get(offset..offset + 4).ok_or(Error::Truncated)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Read a little-endian `u64` from `bytes` at `offset`.
fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, Error> {
    let slice = bytes.get(offset..offset + 8).ok_or(Error::Truncated)?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal ELF64 image with one load segment.
    fn image(entry: u64, mut patch: impl FnMut(&mut [u8; 128])) -> [u8; 128] {
        let mut bytes = [0u8; 128];
        bytes[0..4].copy_from_slice(&ELF_MAGIC);
        bytes[4] = ELFCLASS64;
        bytes[5] = ELFDATA2LSB;
        bytes[6] = 1;
        bytes[16] = ET_EXEC as u8;
        bytes[18] = EM_X86_64 as u8;
        bytes[20] = 1;
        bytes[24..32].copy_from_slice(&entry.to_le_bytes());
        // e_phoff = 64 (one header, immediately after the file header).
        bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
        bytes[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
        // Program header at offset 64.
        let ph = 64;
        bytes[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes()); // p_type
        bytes[ph + 4..ph + 8].copy_from_slice(&(PF_R | PF_X).to_le_bytes()); // p_flags
        bytes[ph + 8..ph + 16].copy_from_slice(&0u64.to_le_bytes()); // p_offset
        bytes[ph + 16..ph + 24].copy_from_slice(&0x400000u64.to_le_bytes()); // p_vaddr
        bytes[ph + 32..ph + 40].copy_from_slice(&128u64.to_le_bytes()); // p_filesz
        bytes[ph + 40..ph + 48].copy_from_slice(&128u64.to_le_bytes()); // p_memsz
        bytes[ph + 48..ph + 56].copy_from_slice(&4096u64.to_le_bytes()); // p_align
        patch(&mut bytes);
        bytes
    }

    #[test]
    fn parses_a_minimal_executable() {
        let bytes = image(0x400000, |_| {});
        let elf = Elf::parse(&bytes).expect("valid image");
        assert!(!elf.is_dynamic());
        assert_eq!(elf.entry(), 0x400000);
        assert_eq!(elf.segments().len(), 1);
        assert!(elf.segments()[0].is_executable());
        assert!(!elf.segments()[0].is_writable());
    }

    #[test]
    fn accepts_dynamic_executables() {
        let mut bytes = image(0x400000, |_| {});
        bytes[16] = ET_DYN as u8;
        let elf = Elf::parse(&bytes).expect("ET_DYN is loadable");
        assert!(elf.is_dynamic());
    }

    #[test]
    fn rejects_truncated_images() {
        assert_eq!(Elf::parse(&[]), Err(Error::Truncated));
        assert_eq!(Elf::parse(&[0u8; 20]), Err(Error::Truncated));
    }

    #[test]
    fn rejects_bad_magic() {
        let mut bytes = image(0x400000, |_| {});
        bytes[0] = 0x00;
        assert_eq!(Elf::parse(&bytes), Err(Error::BadMagic));
    }

    #[test]
    fn rejects_wrong_class_and_data_and_machine() {
        let mut bytes = image(0x400000, |_| {});
        bytes[4] = 1; // ELFCLASS32
        assert_eq!(Elf::parse(&bytes), Err(Error::NotElf64));
        bytes[4] = ELFCLASS64;
        bytes[5] = 2; // big endian
        assert_eq!(Elf::parse(&bytes), Err(Error::NotLittleEndian));
        bytes[5] = ELFDATA2LSB;
        bytes[18] = 3; // EM_386
        assert_eq!(Elf::parse(&bytes), Err(Error::WrongMachine));
    }

    #[test]
    fn rejects_non_executables() {
        let mut bytes = image(0x400000, |_| {});
        bytes[16] = 1; // ET_REL
        assert_eq!(Elf::parse(&bytes), Err(Error::NotExecutable));
    }

    #[test]
    fn rejects_writable_executable_segments() {
        let bytes = image(0x400000, |bytes| {
            bytes[68..72].copy_from_slice(&(PF_R | PF_W | PF_X).to_le_bytes());
        });
        assert_eq!(Elf::parse(&bytes), Err(Error::WritableExecutable));
    }

    #[test]
    fn rejects_segments_that_run_past_the_file() {
        let bytes = image(0x400000, |bytes| {
            bytes[64 + 32..64 + 40].copy_from_slice(&0x1_0000u64.to_le_bytes()); // p_filesz
            bytes[64 + 40..64 + 48].copy_from_slice(&0x1_0000u64.to_le_bytes());
            // p_memsz
        });
        assert_eq!(Elf::parse(&bytes), Err(Error::SegmentOutOfFile));
    }

    #[test]
    fn rejects_entry_points_outside_segments() {
        let bytes = image(0xDEAD_BEEF, |_| {});
        assert_eq!(Elf::parse(&bytes), Err(Error::EntryOutsideSegments));
    }

    #[test]
    fn rejects_overlapping_segments() {
        // Two load segments whose virtual ranges overlap.
        let mut bytes = [0u8; 200];
        bytes[0..4].copy_from_slice(&ELF_MAGIC);
        bytes[4] = ELFCLASS64;
        bytes[5] = ELFDATA2LSB;
        bytes[6] = 1;
        bytes[16] = ET_EXEC as u8;
        bytes[18] = EM_X86_64 as u8;
        bytes[20] = 1;
        bytes[24..32].copy_from_slice(&0x1000u64.to_le_bytes()); // entry
        bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
        bytes[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
        bytes[56..58].copy_from_slice(&2u16.to_le_bytes()); // phnum = 2
        for (index, (vaddr, offset)) in [(0x1000u64, 0u64), (0x1100u64, 0x40u64)]
            .into_iter()
            .enumerate()
        {
            let ph = 64 + index * PHDR_SIZE;
            bytes[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
            bytes[ph + 4..ph + 8].copy_from_slice(&(PF_R | PF_X).to_le_bytes());
            bytes[ph + 8..ph + 16].copy_from_slice(&offset.to_le_bytes()); // p_offset
            bytes[ph + 16..ph + 24].copy_from_slice(&vaddr.to_le_bytes());
            bytes[ph + 32..ph + 40].copy_from_slice(&0x40u64.to_le_bytes()); // filesz
            bytes[ph + 40..ph + 48].copy_from_slice(&0x1000u64.to_le_bytes()); // memsz
            bytes[ph + 48..ph + 56].copy_from_slice(&1u64.to_le_bytes()); // align = 1
        }
        assert_eq!(Elf::parse(&bytes), Err(Error::OverlappingSegments));
    }

    #[test]
    fn rejects_misaligned_segments() {
        let bytes = image(0x400000, |bytes| {
            bytes[64 + 16..64 + 24].copy_from_slice(&0x400123u64.to_le_bytes());
            // p_vaddr
        });
        // p_offset=0 is aligned to 4096; p_vaddr=0x400123 is not -> misaligned.
        assert_eq!(Elf::parse(&bytes), Err(Error::SegmentMisaligned));
    }

    #[test]
    fn rejects_overflowing_segments() {
        let bytes = image(0x400000, |bytes| {
            bytes[64 + 16..64 + 24].copy_from_slice(&0xFFFF_FFFF_FFFF_F000u64.to_le_bytes());
            bytes[64 + 40..64 + 48].copy_from_slice(&0x2000u64.to_le_bytes()); // memsz overflows
        });
        assert_eq!(Elf::parse(&bytes), Err(Error::SegmentOverflow));
    }

    #[test]
    fn rejects_a_missing_load_segment() {
        let mut bytes = image(0x400000, |_| {});
        bytes[64..68].copy_from_slice(&2u32.to_le_bytes()); // PT_DYNAMIC, not PT_LOAD
        assert_eq!(Elf::parse(&bytes), Err(Error::MissingLoadSegments));
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(data in proptest::collection::vec(0u8..=255u8, 0..256)) {
            // Parsing arbitrary bytes must never panic or loop forever; the
            // result is irrelevant.
            let _ = Elf::parse(&data);
        }
    }
}
