//! DEX 041 offsets are relative to the container. `file_size` locates the
//! next header, while shared sections can occur after that header.
use super::{invalid, DexFile, DexFormat};
use crate::Result;
use asc_dex::{container::DEX041_MAGIC, read_u32, Dex, Header};
use std::sync::{Arc, OnceLock};

const HEADER: usize = 120;

pub(super) fn parse(mut bytes: Vec<u8>) -> Result<Vec<DexFile>> {
    let mut entries = Vec::new();
    let mut offset = 0;
    let mut original = [0; HEADER];
    while offset < bytes.len() {
        let chunk = &bytes[offset..];
        if chunk.len() < HEADER || !chunk.starts_with(DEX041_MAGIC) {
            return Err(invalid("truncated or missing DEX 041 logical header"));
        }
        let header = Header::parse(chunk)?;
        let size = header.file_size as usize;
        if header.header_size as usize != HEADER
            || size < HEADER
            || size > chunk.len()
            || offset % 4 != 0
            || read_u32(chunk, 112)? as usize != bytes.len()
            || read_u32(chunk, 116)? as usize != offset
        {
            return Err(invalid(format!(
                "inconsistent DEX 041 container at offset {offset}"
            )));
        }
        // asc-dex reads the header at zero and all offsets from the full slice.
        // Reuse one buffer for indexing, then restore its first header.
        if offset == 0 {
            original.copy_from_slice(&bytes[..HEADER]);
        } else {
            bytes.copy_within(offset..offset + HEADER, 0);
        }
        let dex = Dex::parse(&bytes)?;
        super::validate_tables(&header, offset + HEADER, bytes.len(), true)?;
        if header.map_off != 0 {
            if (header.map_off as usize) < offset + HEADER {
                return Err(invalid("invalid DEX 041 map offset"));
            }
            dex.map()?;
        }
        let classes = super::classes(&dex)?;
        entries.push((offset, header, classes));
        offset += size;
    }
    bytes[..HEADER].copy_from_slice(&original);
    let container_size = bytes.len() as u32;
    let backing = Arc::new(asc_dex::DexFile::new(super::DexBytes::Resident(bytes))?);
    Ok(entries
        .into_iter()
        .map(|(offset, header, classes)| DexFile {
            backing: Arc::clone(&backing),
            paged: None,
            secondary: OnceLock::new(),
            header,
            classes,
            format: DexFormat::Container {
                header_offset: offset as u32,
                container_size,
            },
        })
        .collect())
}

/// The analysis library expects a 112-byte header and a file-wide checksum.
/// All table addresses stay absolute, including references to shared strings.
pub(super) fn analysis_bytes(bytes: &[u8], offset: usize, header: &Header) -> Result<Vec<u8>> {
    let chunk = &bytes[offset..offset + header.file_size as usize];
    if asc_dex::checksum::adler32(&chunk[12..]) != header.checksum {
        return Err(invalid("DEX 041 checksum mismatch"));
    }
    let mut view = bytes.to_vec();
    view.copy_within(offset..offset + HEADER, 0);
    view[32..36].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    view[36..40].copy_from_slice(&112u32.to_le_bytes());
    let checksum = asc_dex::checksum::adler32(&view[12..]);
    view[8..12].copy_from_slice(&checksum.to_le_bytes());
    Ok(view)
}
