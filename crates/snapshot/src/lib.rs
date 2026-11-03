//! The snapshot file format (SRS FR-4.4), version 1.
//!
//! This crate knows nothing about KVM. A snapshot is a set of named, opaque
//! state sections plus an image of guest RAM; `vmm-core` decides what goes in
//! each section (FR-4.1 to FR-4.3) and this crate decides how it is laid out,
//! versioned and checked. Keeping the format separate means every rule below
//! is unit-tested without a VM (NFR-2), and the crate needs no `unsafe`.
//!
//! # Layout
//!
//! All integers are little-endian.
//!
//! ```text
//! offset  size  field
//! 0x00    8     magic "TVMMSNAP"
//! 0x08    4     format version (1)
//! 0x0c    4     metadata length: header + section table + section data, unpadded
//! 0x10    8     RAM offset in the file (page-aligned, >= metadata length)
//! 0x18    8     RAM size in bytes (page-aligned)
//! 0x20    4     section count
//! 0x24    4     CRC-32 of bytes [0, metadata length) with this field as zero
//! 0x28    16*n  section table: tag [8], data offset u32, data length u32
//! ...           section data, in table order
//! ...           zero padding up to the RAM offset
//! RAM     size  guest RAM, a raw image of guest-physical [base, base + size)
//! ```
//!
//! RAM sits at a page-aligned offset so that a clone can `mmap` it straight
//! from the file with `MAP_PRIVATE` (FR-4.6): pages are shared with the page
//! cache until a clone writes to one. Pages that are all zero are not written
//! (the file is sparse there) and read back as zero.
//!
//! The CRC covers the metadata only. RAM is too large to checksum on every
//! restore without making restore time a measurement of the checksum.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// File magic, offset 0.
pub const MAGIC: [u8; 8] = *b"TVMMSNAP";

/// Format version this crate writes and accepts. Bump it on any layout change
/// (CLAUDE.md: changing the snapshot format needs approval first).
pub const FORMAT_VERSION: u32 = 1;

/// Alignment of the RAM image within the file: the x86_64 base page size,
/// which `mmap` requires of file offsets.
pub const PAGE_SIZE: u64 = 4096;

const HEADER_LEN: usize = 0x28;
const TABLE_ENTRY_LEN: usize = 16;
const CRC_OFFSET: usize = 0x24;

/// Upper bounds that make a corrupt header fail fast rather than allocate
/// gigabytes. Real snapshots use about 20 sections and a few hundred KiB.
pub const MAX_SECTIONS: usize = 256;
pub const MAX_METADATA_LEN: usize = 16 << 20;

/// A section name: up to 8 ASCII bytes, zero-padded.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Tag([u8; 8]);

impl Tag {
    /// Build a tag from a short ASCII name. Panics on a name that does not
    /// fit, since tags are compile-time constants in the code that uses them.
    pub const fn new(name: &str) -> Tag {
        let bytes = name.as_bytes();
        assert!(!bytes.is_empty() && bytes.len() <= 8, "a tag is 1 to 8 bytes");
        let mut out = [0u8; 8];
        let mut i = 0;
        while i < bytes.len() {
            assert!(bytes[i].is_ascii_graphic(), "a tag is printable ASCII");
            out[i] = bytes[i];
            i += 1;
        }
        Tag(out)
    }

    pub fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }
}

impl std::fmt::Debug for Tag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(8);
        write!(f, "{}", String::from_utf8_lossy(&self.0[..end]))
    }
}

/// One named blob of state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub tag: Tag,
    pub data: Vec<u8>,
}

/// Everything in a snapshot except RAM, as read back from a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub sections: Vec<Section>,
    /// Where the RAM image starts in the file. Page-aligned.
    pub ram_offset: u64,
    /// Size of the RAM image. Page-aligned.
    pub ram_size: u64,
}

impl Metadata {
    /// The data of section `tag`, if present.
    pub fn section(&self, tag: Tag) -> Option<&[u8]> {
        self.sections.iter().find(|s| s.tag == tag).map(|s| s.data.as_slice())
    }

    /// The data of section `tag`, or `Error::MissingSection`.
    pub fn require(&self, tag: Tag) -> Result<&[u8], Error> {
        self.section(tag).ok_or(Error::MissingSection(tag))
    }
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    BadMagic,
    UnsupportedVersion(u32),
    /// The header contradicts itself or the file; the string says how.
    Corrupt(String),
    ChecksumMismatch { stored: u32, computed: u32 },
    DuplicateSection(Tag),
    MissingSection(Tag),
    TooManySections(usize),
    MetadataTooLarge(usize),
    RamSizeNotPageAligned(u64),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "snapshot I/O: {e}"),
            Error::BadMagic => write!(f, "not a tinyvmm snapshot (bad magic)"),
            Error::UnsupportedVersion(v) => {
                write!(f, "snapshot format version {v}; this build reads version {FORMAT_VERSION}")
            }
            Error::Corrupt(why) => write!(f, "corrupt snapshot: {why}"),
            Error::ChecksumMismatch { stored, computed } => {
                write!(f, "snapshot metadata checksum mismatch: stored {stored:#010x}, computed {computed:#010x}")
            }
            Error::DuplicateSection(t) => write!(f, "snapshot section {t:?} appears twice"),
            Error::MissingSection(t) => write!(f, "snapshot has no {t:?} section"),
            Error::TooManySections(n) => write!(f, "{n} snapshot sections; the limit is {MAX_SECTIONS}"),
            Error::MetadataTooLarge(n) => write!(f, "{n} bytes of snapshot metadata; the limit is {MAX_METADATA_LEN}"),
            Error::RamSizeNotPageAligned(n) => write!(f, "RAM size {n:#x} is not a multiple of {PAGE_SIZE}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// CRC-32 as used by zlib, PNG and Ethernet (IEEE 802.3): reflected
/// polynomial 0xEDB88320, initial value and final XOR 0xFFFFFFFF. Bitwise,
/// because it runs over a few hundred KiB of metadata at most.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn round_up_to_page(n: u64) -> u64 {
    n.div_ceil(PAGE_SIZE) * PAGE_SIZE
}

/// Serialize the metadata of a snapshot with `ram_size` bytes of RAM. Returns
/// the metadata bytes, padded with zeros to the RAM offset.
pub fn encode_metadata(sections: &[Section], ram_size: u64) -> Result<Vec<u8>, Error> {
    if ram_size % PAGE_SIZE != 0 {
        return Err(Error::RamSizeNotPageAligned(ram_size));
    }
    if sections.len() > MAX_SECTIONS {
        return Err(Error::TooManySections(sections.len()));
    }
    for (i, s) in sections.iter().enumerate() {
        if sections[..i].iter().any(|earlier| earlier.tag == s.tag) {
            return Err(Error::DuplicateSection(s.tag));
        }
    }

    let table_end = HEADER_LEN + TABLE_ENTRY_LEN * sections.len();
    let metadata_len = table_end + sections.iter().map(|s| s.data.len()).sum::<usize>();
    if metadata_len > MAX_METADATA_LEN {
        return Err(Error::MetadataTooLarge(metadata_len));
    }
    let ram_offset = round_up_to_page(metadata_len as u64);

    let mut out = Vec::with_capacity(ram_offset as usize);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&(metadata_len as u32).to_le_bytes());
    out.extend_from_slice(&ram_offset.to_le_bytes());
    out.extend_from_slice(&ram_size.to_le_bytes());
    out.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC, filled in below
    debug_assert_eq!(out.len(), HEADER_LEN);

    let mut data_offset = table_end;
    for s in sections {
        out.extend_from_slice(s.tag.as_bytes());
        out.extend_from_slice(&(data_offset as u32).to_le_bytes());
        out.extend_from_slice(&(s.data.len() as u32).to_le_bytes());
        data_offset += s.data.len();
    }
    for s in sections {
        out.extend_from_slice(&s.data);
    }
    debug_assert_eq!(out.len(), metadata_len);

    let crc = crc32(&out);
    out[CRC_OFFSET..CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
    out.resize(ram_offset as usize, 0);
    Ok(out)
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// The metadata length recorded in a header, after checking magic and version.
/// `header` must be at least the header's fixed size.
fn metadata_len_from_header(header: &[u8]) -> Result<usize, Error> {
    if header.len() < HEADER_LEN {
        return Err(Error::Corrupt(format!("{} bytes is shorter than the header", header.len())));
    }
    if header[..8] != MAGIC {
        return Err(Error::BadMagic);
    }
    let version = u32_at(header, 0x08);
    if version != FORMAT_VERSION {
        return Err(Error::UnsupportedVersion(version));
    }
    let len = u32_at(header, 0x0c) as usize;
    if len > MAX_METADATA_LEN {
        return Err(Error::MetadataTooLarge(len));
    }
    if len < HEADER_LEN {
        return Err(Error::Corrupt(format!("metadata length {len} is shorter than the header")));
    }
    Ok(len)
}

/// Parse and verify metadata produced by [`encode_metadata`]. `bytes` may be
/// longer than the metadata (for instance, the whole file).
pub fn decode_metadata(bytes: &[u8]) -> Result<Metadata, Error> {
    let len = metadata_len_from_header(bytes)?;
    if bytes.len() < len {
        return Err(Error::Corrupt(format!("metadata length {len} exceeds the {} bytes available", bytes.len())));
    }
    let meta = &bytes[..len];

    // Checksum first: every later check then runs on bytes known to be intact.
    let stored = u32_at(meta, CRC_OFFSET);
    let mut zeroed = meta.to_vec();
    zeroed[CRC_OFFSET..CRC_OFFSET + 4].fill(0);
    let computed = crc32(&zeroed);
    if stored != computed {
        return Err(Error::ChecksumMismatch { stored, computed });
    }

    let ram_offset = u64_at(meta, 0x10);
    let ram_size = u64_at(meta, 0x18);
    let count = u32_at(meta, 0x20) as usize;
    if ram_offset % PAGE_SIZE != 0 || ram_offset < len as u64 {
        return Err(Error::Corrupt(format!("RAM offset {ram_offset:#x} is unaligned or overlaps the metadata")));
    }
    if ram_size % PAGE_SIZE != 0 {
        return Err(Error::RamSizeNotPageAligned(ram_size));
    }
    if count > MAX_SECTIONS {
        return Err(Error::TooManySections(count));
    }
    let table_end = HEADER_LEN + TABLE_ENTRY_LEN * count;
    if table_end > len {
        return Err(Error::Corrupt(format!("{count} table entries do not fit in {len} bytes")));
    }

    let mut sections: Vec<Section> = Vec::with_capacity(count);
    for i in 0..count {
        let entry = &meta[HEADER_LEN + TABLE_ENTRY_LEN * i..][..TABLE_ENTRY_LEN];
        let tag = Tag(entry[..8].try_into().unwrap());
        let offset = u32_at(entry, 8) as usize;
        let length = u32_at(entry, 12) as usize;
        let end = offset.checked_add(length).filter(|&e| offset >= table_end && e <= len);
        let Some(end) = end else {
            return Err(Error::Corrupt(format!("section {tag:?} at {offset:#x}+{length:#x} is outside the data area")));
        };
        if sections.iter().any(|s| s.tag == tag) {
            return Err(Error::DuplicateSection(tag));
        }
        sections.push(Section { tag, data: meta[offset..end].to_vec() });
    }

    Ok(Metadata { sections, ram_offset, ram_size })
}

/// Write a snapshot to `path`: metadata, then `ram` at the RAM offset.
///
/// Writes to `path` with `.tmp` appended and renames it into place, so a
/// crash mid-write never leaves a truncated file under the final name.
pub fn write_file(path: &Path, sections: &[Section], ram: &[u8]) -> Result<(), Error> {
    let metadata = encode_metadata(sections, ram.len() as u64)?;
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp = Path::new(&tmp_name);

    let result = (|| -> Result<(), Error> {
        let mut file = File::create(tmp)?;
        file.write_all(&metadata)?;
        // Skip all-zero pages, leaving holes; most of a fresh guest's RAM is zero.
        let page = PAGE_SIZE as usize;
        let mut pos = 0;
        while pos < ram.len() {
            let start = pos;
            let zero = ram[pos..pos + page].iter().all(|&b| b == 0);
            while pos < ram.len() && ram[pos..pos + page].iter().all(|&b| b == 0) == zero {
                pos += page;
            }
            if zero {
                file.seek(SeekFrom::Current((pos - start) as i64))?;
            } else {
                file.write_all(&ram[start..pos])?;
            }
        }
        // Holes at the end need an explicit length.
        file.set_len(metadata.len() as u64 + ram.len() as u64)?;
        file.sync_all()?;
        Ok(())
    })();

    match result {
        Ok(()) => fs::rename(tmp, path).map_err(Error::Io),
        Err(e) => {
            let _ = fs::remove_file(tmp);
            Err(e)
        }
    }
}

/// Read and verify a snapshot's metadata, and check that the file is long
/// enough to hold the RAM image it describes. RAM itself is not read: the
/// caller maps it from the file at `ram_offset`.
pub fn read_metadata(file: &mut File) -> Result<Metadata, Error> {
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; HEADER_LEN];
    file.read_exact(&mut header).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => Error::Corrupt("file is shorter than the header".into()),
        _ => Error::Io(e),
    })?;
    let len = metadata_len_from_header(&header)?;
    let mut meta = vec![0u8; len];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut meta).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => Error::Corrupt("file ends inside the metadata".into()),
        _ => Error::Io(e),
    })?;
    let metadata = decode_metadata(&meta)?;

    let file_len = file.metadata()?.len();
    let needed = metadata.ram_offset + metadata.ram_size;
    if file_len < needed {
        return Err(Error::Corrupt(format!("file is {file_len} bytes but the RAM image ends at {needed}")));
    }
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Tag = Tag::new("ALPHA");
    const B: Tag = Tag::new("B");

    fn sample() -> Vec<Section> {
        vec![
            Section { tag: A, data: b"first section".to_vec() },
            Section { tag: B, data: vec![] },
            Section { tag: Tag::new("CCCCCCCC"), data: (0..=255).collect() },
        ]
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        // The catalogue check value for CRC-32/ISO-HDLC.
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn metadata_round_trips() {
        let bytes = encode_metadata(&sample(), 16 * PAGE_SIZE).unwrap();
        let meta = decode_metadata(&bytes).unwrap();
        assert_eq!(meta.sections, sample());
        assert_eq!(meta.ram_size, 16 * PAGE_SIZE);
        assert_eq!(meta.ram_offset, bytes.len() as u64);
        assert_eq!(meta.section(A), Some(&b"first section"[..]));
        assert!(matches!(meta.require(Tag::new("NOPE")), Err(Error::MissingSection(_))));
    }

    #[test]
    fn ram_offset_is_page_aligned_and_past_the_metadata() {
        for extra in [0usize, 1, 4096, 5000] {
            let mut sections = sample();
            sections.push(Section { tag: Tag::new("PAD"), data: vec![7; extra] });
            let bytes = encode_metadata(&sections, PAGE_SIZE).unwrap();
            let meta = decode_metadata(&bytes).unwrap();
            assert_eq!(meta.ram_offset % PAGE_SIZE, 0);
            assert!(meta.ram_offset as usize >= HEADER_LEN + 16 * sections.len() + extra);
        }
    }

    #[test]
    fn every_flipped_metadata_bit_is_detected() {
        let bytes = encode_metadata(&sample(), PAGE_SIZE).unwrap();
        let len = u32_at(&bytes, 0x0c) as usize;
        for byte in 0..len {
            for bit in 0..8 {
                let mut bad = bytes.clone();
                bad[byte] ^= 1 << bit;
                assert!(decode_metadata(&bad).is_err(), "flip of byte {byte:#x} bit {bit} went unnoticed");
            }
        }
    }

    #[test]
    fn rejects_wrong_magic_and_version() {
        let mut bytes = encode_metadata(&sample(), PAGE_SIZE).unwrap();
        bytes[0] = b'X';
        assert!(matches!(decode_metadata(&bytes), Err(Error::BadMagic)));

        let mut bytes = encode_metadata(&sample(), PAGE_SIZE).unwrap();
        bytes[0x08..0x0c].copy_from_slice(&2u32.to_le_bytes());
        assert!(matches!(decode_metadata(&bytes), Err(Error::UnsupportedVersion(2))));
    }

    #[test]
    fn rejects_truncation() {
        let bytes = encode_metadata(&sample(), PAGE_SIZE).unwrap();
        for cut in [0, 7, HEADER_LEN - 1, HEADER_LEN + 3, u32_at(&bytes, 0x0c) as usize - 1] {
            assert!(decode_metadata(&bytes[..cut]).is_err(), "truncation to {cut} bytes went unnoticed");
        }
    }

    #[test]
    fn rejects_duplicate_tags_and_unaligned_ram() {
        let dup = vec![Section { tag: A, data: vec![1] }, Section { tag: A, data: vec![2] }];
        assert!(matches!(encode_metadata(&dup, PAGE_SIZE), Err(Error::DuplicateSection(_))));
        assert!(matches!(encode_metadata(&sample(), PAGE_SIZE + 1), Err(Error::RamSizeNotPageAligned(_))));
    }

    #[test]
    fn rejects_a_section_pointing_outside_the_data_area() {
        // A table entry that is internally consistent with the CRC (recomputed)
        // but points into the header must still be refused.
        let mut bytes = encode_metadata(&sample(), PAGE_SIZE).unwrap();
        bytes[HEADER_LEN + 8..HEADER_LEN + 12].copy_from_slice(&0u32.to_le_bytes());
        let len = u32_at(&bytes, 0x0c) as usize;
        bytes[CRC_OFFSET..CRC_OFFSET + 4].fill(0);
        let crc = crc32(&bytes[..len]);
        bytes[CRC_OFFSET..CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(decode_metadata(&bytes), Err(Error::Corrupt(_))));
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tinyvmm-snapshot-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn file_round_trips_with_sparse_ram() {
        let dir = scratch_dir("roundtrip");
        let path = dir.join("snap");
        // Pages: data, zero, zero, data, zero (trailing hole).
        let mut ram = vec![0u8; 5 * PAGE_SIZE as usize];
        ram[10] = 0xaa;
        ram[3 * PAGE_SIZE as usize + 4095] = 0x55;
        write_file(&path, &sample(), &ram).unwrap();
        assert!(!dir.join("snap.tmp").exists());

        let mut file = File::open(&path).unwrap();
        let meta = read_metadata(&mut file).unwrap();
        assert_eq!(meta.sections, sample());
        assert_eq!(meta.ram_size, ram.len() as u64);

        let mut back = vec![0u8; ram.len()];
        file.seek(SeekFrom::Start(meta.ram_offset)).unwrap();
        file.read_exact(&mut back).unwrap();
        assert!(back == ram, "RAM image differs after the round trip");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_metadata_rejects_a_file_too_short_for_its_ram() {
        let dir = scratch_dir("short");
        let path = dir.join("snap");
        write_file(&path, &sample(), &vec![1u8; 4 * PAGE_SIZE as usize]).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        file.set_len(len - 1).unwrap();
        let mut file = File::open(&path).unwrap();
        assert!(matches!(read_metadata(&mut file), Err(Error::Corrupt(_))));
        fs::remove_dir_all(&dir).unwrap();
    }
}
