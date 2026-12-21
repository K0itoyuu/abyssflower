//! ART CompactDex 001. The main section contains the header and fixed ID
//! tables. Data references (including code_off) are relative to DataBegin,
//! which can be shared by several main sections. Build an internal standard
//! DEX view so all consumers use the same exception, debug and annotation data.
use super::{invalid, DexFile, DexFormat};
use crate::Result;
use asc_dex::{
    class_data::ClassData,
    leb128::{read_sleb128, read_uleb128, write_uleb128},
    map_type as map, read_u16, read_u32, Header, MapItem,
};
use std::collections::{BTreeMap, HashSet};

const HEADER: usize = 136;
fn offset(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| invalid("CompactDEX offset exceeds 32 bits"))
}
fn put(buf: &mut [u8], pos: usize, n: u32) -> Result<()> {
    buf.get_mut(pos..)
        .and_then(|s| s.get_mut(..4))
        .ok_or_else(|| invalid("truncated CompactDEX offset"))?
        .copy_from_slice(&n.to_le_bytes());
    Ok(())
}
fn align(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
fn table(data: &[u8], start: usize, count: u32, stride: usize) -> Result<std::ops::Range<usize>> {
    let end = (count as usize)
        .checked_mul(stride)
        .and_then(|size| start.checked_add(size))
        .filter(|&end| end <= data.len())
        .ok_or_else(|| invalid("truncated CompactDEX table"))?;
    Ok(start..end)
}

/// ART stores one big-endian presence mask and unsigned deltas per 16 IDs.
/// Offsets can decrease between methods, so delta addition wraps at 32 bits.
fn debug_offsets(main: &[u8], data: &[u8], count: u32) -> Result<Vec<u32>> {
    let pos = read_u32(main, 116)? as usize;
    let index = read_u32(main, 120)? as usize;
    let base = read_u32(main, 124)?;
    let mut offsets = vec![0; count as usize];
    if pos == 0 && index == 0 && base == 0 {
        return Ok(offsets);
    }
    let bytes = data
        .get(pos..)
        .ok_or_else(|| invalid("invalid CompactDEX debug offset table"))?;
    let indices = table(bytes, index, count.div_ceil(16), 4)?;
    let index_end = indices.end;
    for (chunk, at) in offsets.chunks_mut(16).zip(indices.step_by(4)) {
        let mut p = read_u32(bytes, at)? as usize;
        let end = if at + 4 < index_end {
            read_u32(bytes, at + 4)? as usize
        } else {
            index
        };
        if end > index || end < p || end - p < 2 {
            return Err(invalid("invalid CompactDEX debug block"));
        }
        let mask = read_u16(bytes, p)?.swap_bytes();
        p += 2;
        let mut current = base;
        for (bit, entry) in chunk.iter_mut().enumerate() {
            if mask & (1 << bit) == 0 {
                continue;
            }
            let (delta, n) = read_uleb128(&bytes[..end], p)?;
            p += n;
            current = current.wrapping_add(delta);
            if current == 0 || current as usize >= data.len() {
                return Err(invalid("invalid CompactDEX debug address"));
            }
            *entry = current;
        }
    }
    Ok(offsets)
}

/// A code item starts with four 4-bit sizes and an 11-bit instruction
/// count. Flagged high words precede the item, in reverse traversal order.
struct Code<'a> {
    sizes: [u16; 4],
    insns: &'a [u8],
    catches: &'a [u8],
    range: std::ops::Range<usize>,
}
impl<'a> Code<'a> {
    fn read(data: &'a [u8], start: usize) -> Result<Self> {
        if !start.is_multiple_of(2) {
            return Err(invalid("unaligned CompactDEX code item"));
        }
        let fields = read_u16(data, start)?;
        let flags = read_u16(data, start + 2)?;
        let mut head = start;
        let mut previous = || -> Result<u16> {
            head = head
                .checked_sub(2)
                .ok_or_else(|| invalid("truncated CompactDEX preheader"))?;
            Ok(read_u16(data, head)?)
        };
        let mut count = u32::from(flags >> 5);
        if flags & 16 != 0 {
            let extra = u32::from(previous()?) | (u32::from(previous()?) << 16);
            count = count
                .checked_add(extra)
                .ok_or_else(|| invalid("CompactDEX instruction count overflow"))?;
        }
        let mut sizes = [0; 4];
        for (i, size) in sizes.iter_mut().enumerate() {
            *size = (fields >> (12 - 4 * i)) & 15;
            if flags & (1 << i) != 0 {
                *size = size
                    .checked_add(previous()?)
                    .ok_or_else(|| invalid("CompactDEX preheader size overflow"))?;
            }
        }
        sizes[0] = sizes[0]
            .checked_add(sizes[1])
            .ok_or_else(|| invalid("CompactDEX register count overflow"))?;
        let span = table(data, start + 4, count, 2)?;
        let end = span.end;
        let mut tries = end;
        let mut p = end;
        if sizes[3] != 0 {
            // try_item alignment is relative to the data area, even when
            // the compact code header itself starts on a half-word boundary.
            tries = end.next_multiple_of(4);
            p = table(data, tries, u32::from(sizes[3]), 8)?.end;
            let (handlers, n) = read_uleb128(data, p)?;
            p += n;
            for _ in 0..handlers {
                let (size, n) = read_sleb128(data, p)?;
                p += n;
                for _ in 0..size.unsigned_abs() {
                    p += read_uleb128(data, p)?.1;
                    p += read_uleb128(data, p)?.1;
                }
                if size <= 0 {
                    p += read_uleb128(data, p)?.1;
                }
            }
        }
        Ok(Self {
            sizes,
            insns: &data[span],
            catches: &data[tries..p],
            range: head..p,
        })
    }
    fn append(&self, out: &mut Vec<u8>, debug: u32) -> Result<u32> {
        align(out);
        let start = offset(out.len())?;
        for n in self.sizes {
            out.extend(n.to_le_bytes());
        }
        out.extend(debug.to_le_bytes());
        out.extend(offset(self.insns.len() / 2)?.to_le_bytes());
        out.extend_from_slice(self.insns);
        if !self.catches.is_empty() {
            align(out);
            out.extend_from_slice(self.catches);
        }
        Ok(start)
    }
}

struct Image<'a> {
    data: &'a [u8],
    base: u32,
    out: Vec<u8>,
    visited: HashSet<(u16, u32)>,
}
impl Image<'_> {
    fn absolute(&self, relative: u32) -> Result<u32> {
        if relative == 0 {
            return Ok(0);
        }
        if relative as usize >= self.data.len() {
            return Err(invalid("CompactDEX reference outside shared data"));
        }
        self.base
            .checked_add(relative)
            .ok_or_else(|| invalid("CompactDEX data offset overflow"))
    }
    fn relocate(&mut self, at: usize) -> Result<u32> {
        let to = self.absolute(read_u32(&self.out, at)?)?;
        put(&mut self.out, at, to)?;
        Ok(to)
    }
    // Walk reachable sets rather than assuming a dense section. Several
    // directories may point to the same set in the shared data area.
    fn annotations(&mut self, at: usize, kind: u16) -> Result<()> {
        let to = self.relocate(at)?;
        if to == 0 || !self.visited.insert((kind, to)) {
            return Ok(());
        }
        let p = to as usize;
        if kind == map::ANNOTATIONS_DIRECTORY {
            self.annotations(p, map::ANNOTATION_SET)?;
            let mut first = p + 16;
            for (count, child) in [
                (p + 4, map::ANNOTATION_SET),
                (p + 8, map::ANNOTATION_SET),
                (p + 12, map::ANNOTATION_SET_REF_LIST),
            ] {
                let range = table(&self.out, first, read_u32(&self.out, count)?, 8)?;
                first = range.end;
                for item in range.step_by(8) {
                    self.annotations(item + 4, child)?;
                }
            }
        } else {
            let range = table(&self.out, p + 4, read_u32(&self.out, p)?, 4)?;
            for item in range.step_by(4) {
                if kind == map::ANNOTATION_SET_REF_LIST {
                    self.annotations(item, map::ANNOTATION_SET)?;
                } else {
                    self.relocate(item)?;
                }
            }
        }
        Ok(())
    }
    fn map_items(&mut self, at: u32) -> Result<Vec<MapItem>> {
        let mut result = vec![];
        if at == 0 {
            return Ok(result);
        }
        let pos = at as usize;
        let count = read_u32(self.data, pos)?;
        let mut kinds = HashSet::new();
        for row in table(self.data, pos + 4, count, 12)?.step_by(12) {
            let kind = read_u16(self.data, row)?;
            if !kinds.insert(kind) {
                return Err(invalid("duplicate CompactDEX map item"));
            }
            let size = read_u32(self.data, row + 4)?;
            let mut addr = read_u32(self.data, row + 8)?;
            match kind {
                map::CALL_SITE_ID => {
                    for i in
                        table(&self.out[..self.base as usize], addr as usize, size, 4)?.step_by(4)
                    {
                        self.relocate(i)?;
                    }
                }
                map::CODE | map::CLASS_DATA | map::MAP_LIST => continue,
                map::HEADER..=map::METHOD_HANDLE => {}
                _ => addr = self.absolute(addr)?,
            }
            result.push(MapItem {
                kind,
                size,
                offset: addr,
            });
        }
        Ok(result)
    }
    fn finish(mut self, mut items: Vec<MapItem>) -> Result<Vec<u8>> {
        align(&mut self.out);
        if !items.is_empty() {
            let pos = offset(self.out.len())?;
            put(&mut self.out, 52, pos)?;
            items.push(MapItem {
                kind: map::MAP_LIST,
                size: 1,
                offset: pos,
            });
            items.sort_by_key(|m| m.offset);
            self.out.extend(offset(items.len())?.to_le_bytes());
            for item in items {
                self.out.extend(u32::from(item.kind).to_le_bytes());
                self.out.extend(item.size.to_le_bytes());
                self.out.extend(item.offset.to_le_bytes());
            }
        } else {
            put(&mut self.out, 52, 0)?;
        }
        let size = offset(self.out.len())?;
        put(&mut self.out, 32, size)?;
        put(&mut self.out, 36, 112)?;
        put(&mut self.out, 104, size - self.base)?;
        put(&mut self.out, 108, self.base)?;
        asc_dex::checksum::seal(&mut self.out);
        Ok(self.out)
    }
}

// A new code address can change the length of its ULEB128 encoding. Write
// complete class_data items after the expanded code and update class_defs.
fn encode_members(out: &mut Vec<u8>, cd: &ClassData) -> Result<()> {
    for count in [
        cd.static_fields.len(),
        cd.instance_fields.len(),
        cd.direct_methods.len(),
        cd.virtual_methods.len(),
    ] {
        write_uleb128(out, offset(count)?);
    }
    for group in [&cd.static_fields, &cd.instance_fields] {
        let mut last = 0;
        for field in group {
            write_uleb128(
                out,
                field
                    .field_idx
                    .checked_sub(last)
                    .ok_or_else(|| invalid("invalid CompactDEX field index"))?,
            );
            write_uleb128(out, field.access_flags);
            last = field.field_idx;
        }
    }
    for group in [&cd.direct_methods, &cd.virtual_methods] {
        let mut last = 0;
        for method in group {
            write_uleb128(
                out,
                method
                    .method_idx
                    .checked_sub(last)
                    .ok_or_else(|| invalid("invalid CompactDEX method index"))?,
            );
            write_uleb128(out, method.access_flags);
            write_uleb128(out, method.code_off);
            last = method.method_idx;
        }
    }
    Ok(())
}

pub(super) fn parse(main: &[u8], shared: Option<&[u8]>) -> Result<DexFile> {
    if !main.starts_with(b"cdex001\0") || main.len() < HEADER {
        return Err(invalid("expected CompactDEX 001 header"));
    }
    let mut prefix = main[..112].to_vec();
    prefix[..8].copy_from_slice(b"dex\n039\0");
    let mut h = Header::parse(&prefix)?;
    let size = h.file_size as usize;
    if h.header_size as usize != HEADER
        || size < HEADER
        || size > main.len()
        || !size.is_multiple_of(4)
    {
        return Err(invalid("invalid CompactDEX main section"));
    }
    let data = match shared {
        Some(s) => s,
        None if h.data_off as usize >= size => main.get(h.data_off as usize..).unwrap_or_default(),
        None => return Err(invalid("missing CompactDEX shared data section")),
    }
    .get(..h.data_size as usize)
    .ok_or_else(|| {
        invalid("truncated CompactDEX shared data section (use --cdex-data for separate data)")
    })?;
    let owned_start = read_u32(main, 128)?;
    let owned_end = read_u32(main, 132)?;
    if owned_start > owned_end || owned_end > h.data_size || h.method_ids.size > 65536 {
        return Err(invalid("invalid CompactDEX data range or method count"));
    }
    let feature_flags = read_u32(main, 112)?;
    // Validate the fixed tables against only the main section.
    h.data_off = 0;
    h.data_size = 0;
    super::validate_tables(&h, HEADER, size, false)?;
    let debug = debug_offsets(main, data, h.method_ids.size)?;
    let mut out = main[..size].to_vec();
    out[..112].copy_from_slice(&prefix);
    out[112..HEADER].fill(0);
    out.extend_from_slice(data);
    let mut image = Image {
        data,
        base: h.file_size,
        out,
        visited: HashSet::new(),
    };
    let mut items = image.map_items(h.map_off)?;
    image.relocate(48)?; // link_off
    for i in table(main, h.string_ids.off as usize, h.string_ids.size, 4)?.step_by(4) {
        image.relocate(i)?;
    }
    for i in table(main, h.proto_ids.off as usize, h.proto_ids.size, 12)?.step_by(12) {
        image.relocate(i + 8)?;
    }
    let mut members = vec![];
    let mut code_ranges = BTreeMap::new();
    let mut class_bytes = 0usize;
    align(&mut image.out);
    let code_start = offset(image.out.len())?;
    for def in table(main, h.class_defs.off as usize, h.class_defs.size, 32)?.step_by(32) {
        image.relocate(def + 12)?;
        image.annotations(def + 20, map::ANNOTATIONS_DIRECTORY)?;
        image.relocate(def + 28)?;
        let start = read_u32(main, def + 24)? as usize;
        if start == 0 {
            continue;
        }
        let mut cd = ClassData::parse(data, start)?;
        class_bytes = class_bytes.saturating_add(cd.end - start);
        if class_bytes > data.len() {
            return Err(invalid("overlapping CompactDEX class data"));
        }
        for m in cd.direct_methods.iter_mut().chain(&mut cd.virtual_methods) {
            let info = *debug
                .get(m.method_idx as usize)
                .ok_or_else(|| invalid("CompactDEX method index out of bounds"))?;
            if m.code_off == 0 {
                continue;
            }
            let code = Code::read(data, m.code_off as usize)?;
            // CompactDex 001 does not deduplicate code items. Limit the
            // expansion to disjoint input regions, including their preheaders.
            if code_ranges
                .range(..code.range.end)
                .next_back()
                .is_some_and(|(_, end)| *end > code.range.start)
            {
                return Err(invalid("overlapping CompactDEX code items"));
            }
            code_ranges.insert(code.range.start, code.range.end);
            let debug_off = image.absolute(info)?;
            m.code_off = code.append(&mut image.out, debug_off)?;
        }
        members.push((def, cd));
    }
    if !code_ranges.is_empty() {
        items.push(MapItem {
            kind: map::CODE,
            size: offset(code_ranges.len())?,
            offset: code_start,
        });
    }
    if !members.is_empty() {
        items.push(MapItem {
            kind: map::CLASS_DATA,
            size: offset(members.len())?,
            offset: offset(image.out.len())?,
        });
    }
    for (def, cd) in members {
        let at = offset(image.out.len())?;
        put(&mut image.out, def + 24, at)?;
        encode_members(&mut image.out, &cd)?;
    }
    DexFile::standard(image.finish(items)?, DexFormat::Compact { feature_flags })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_preheader_extends_all_fields_and_aligns_tries() {
        // The instruction count is 2049. Sizes are locals, ins, outs, tries.
        // Both the initial instruction and the header start at 2 mod 4.
        let mut buf = vec![0; 2];
        for word in [16u16, 32, 16, 32, 0, 2048, 0x4320, 0x003f] {
            buf.extend(word.to_le_bytes());
        }
        buf.resize(buf.len() + 2049 * 2, 0);
        assert!(buf.len().is_multiple_of(4));
        for _ in 0..16 {
            buf.extend([0, 0, 0, 0, 1, 0, 1, 0]);
        }
        buf.extend([1, 0, 0]); // one catch-all, handler pc 0
        let code = Code::read(&buf, 14).unwrap();
        assert_eq!(code.sizes, [55, 19, 34, 16]);
        assert_eq!(code.range, 2..buf.len());
        let mut expanded = vec![];
        code.append(&mut expanded, 0).unwrap();
        let parsed = asc_dex::code::CodeItem::parse(&expanded, 0).unwrap();
        assert_eq!(parsed.insns_size(), 2049);
        assert_eq!(parsed.tries.len(), 16);
        assert_eq!(
            parsed.handler_for(&parsed.tries[0]).unwrap().catch_all_addr,
            Some(0)
        );
        assert!(Code::read(&buf[14..], 0).is_err());
        assert!(Code::read(&buf[..buf.len() - 1], 14).is_err());
    }
}
