//! Android bytecode. Indexing, inspection and Smali share a logical DEX view.
//! Only source generation or explicit SSA analysis builds a semantic DEX model.
mod analysis;
mod archive;
mod compact;
mod compat;
mod container;
mod desugar;
mod kotlin;
mod lower;
mod render;
pub mod resources;
mod stackify;

use crate::decompiler::validate_class_name;
use crate::{DecompileError, Result};
pub use analysis::{DexAnalysis, MethodAnalysis};
pub use archive::{ClassLocation, DexRepository};
pub use asc_dalvik as dalvik;
pub use asc_dex as format;
use asc_dex::{class_data::ClassData, code::CodeItem, debug_info::DebugInfo, Dex, Header};
use std::sync::{Arc, OnceLock};

fn invalid(message: impl Into<String>) -> DecompileError {
    DecompileError::Android(message.into())
}

#[derive(Debug)]
pub struct DexClass {
    descriptor: String,
    pub definition: asc_dex::ClassDef,
    pub index: u32,
}

impl DexClass {
    pub fn descriptor(&self) -> &str {
        &self.descriptor
    }
    pub fn name(&self) -> &str {
        &self.descriptor[1..self.descriptor.len() - 1]
    }
}

/// Original format of one logical DEX. Compact files have a normalized
/// standard DEX view. Container offsets remain absolute in `view()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DexFormat {
    Standard,
    Container {
        header_offset: u32,
        container_size: u32,
    },
    Compact {
        feature_flags: u32,
    },
}

enum DexBytes {
    Resident(Vec<u8>),
    Paged(memmap2::Mmap),
}

impl AsRef<[u8]> for DexBytes {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Resident(bytes) => bytes,
            Self::Paged(view) => view,
        }
    }
}

type Backing = Arc<asc_dex::DexFile<DexBytes>>;

impl DexBytes {
    fn mapped(file: &std::fs::File) -> Result<Backing> {
        // SAFETY: page_out creates an anonymous private file, finishes all
        // writes before mapping it, and never exposes or mutates the handle.
        let view = unsafe { memmap2::Mmap::map(file)? };
        Ok(Arc::new(asc_dex::DexFile::new(Self::Paged(view))?))
    }
}

/// Owned file with lazy table, annotation, method and debug-info access.
pub struct DexFile {
    backing: Backing,
    paged: Option<Arc<std::fs::File>>,
    secondary: OnceLock<asc_dex::DexFile<Vec<u8>>>,
    header: Header,
    format: DexFormat,
    classes: Arc<[DexClass]>,
}

fn validate_tables(h: &Header, start: usize, limit: usize, container: bool) -> Result<()> {
    if h.endian_tag != 0x12345678 {
        return Err(invalid("invalid DEX byte order"));
    }
    let mut tables = [
        (&h.string_ids, 4),
        (&h.type_ids, 4),
        (&h.proto_ids, 12),
        (&h.field_ids, 8),
        (&h.method_ids, 8),
        (&h.class_defs, 32),
    ];
    if container {
        tables.sort_unstable_by_key(|(s, _)| s.off);
    }
    let mut end = start as u64;
    for (s, stride) in tables {
        if s.size == 0 && s.off == 0 {
            continue;
        }
        if s.size == 0 || s.off % 4 != 0 || u64::from(s.off) < end {
            return Err(invalid("invalid DEX index layout"));
        }
        end = u64::from(s.off) + u64::from(s.size) * stride;
    }
    if end > limit as u64
        || (!container && h.data_size != 0 && u64::from(h.data_off) < end)
        || u64::from(h.data_off) + u64::from(h.data_size) > limit as u64
    {
        return Err(invalid("DEX section outside file"));
    }
    Ok(())
}

fn classes(dex: &Dex<'_>) -> Result<Arc<[DexClass]>> {
    let mut classes = Vec::new();
    for (index, def) in dex.class_defs().enumerate() {
        let definition = def?;
        let descriptor = dex.type_descriptor(definition.class_idx)?;
        let name = descriptor
            .strip_prefix('L')
            .and_then(|s| s.strip_suffix(';'))
            .filter(|s| !s.contains([';', '[', '.']))
            .ok_or_else(|| invalid("invalid class descriptor"))?;
        validate_class_name(name)?;
        classes.push(DexClass {
            descriptor,
            definition,
            index: index as u32,
        });
    }

    Ok(classes.into())
}

impl DexFile {
    /// Parse one logical DEX. For multi-header containers use `parse_all`
    /// or `DexRepository::parse` to retain all class definitions.
    pub fn parse(bytes: impl Into<Vec<u8>>) -> Result<Self> {
        let mut files = Self::parse_all(bytes)?;
        if files.len() != 1 {
            return Err(invalid(
                "multiple logical DEX files, use DexFile::parse_all or DexRepository::parse",
            ));
        }
        Ok(files.remove(0))
    }
    /// Parse all logical headers, sharing the physical input during indexing.
    pub fn parse_all(bytes: impl Into<Vec<u8>>) -> Result<Vec<Self>> {
        let bytes = bytes.into();
        if bytes.starts_with(asc_dex::container::DEX041_MAGIC) {
            return container::parse(bytes);
        }
        if bytes.starts_with(b"cdex") {
            return compact::parse(&bytes, None).map(|file| vec![file]);
        }
        Self::standard(bytes, DexFormat::Standard).map(|file| vec![file])
    }
    /// Read an ART CompactDex whose shared data area is stored separately.
    pub fn parse_compact(main: &[u8], shared_data: &[u8]) -> Result<Self> {
        compact::parse(main, Some(shared_data))
    }

    fn standard(bytes: Vec<u8>, format: DexFormat) -> Result<Self> {
        let raw = asc_dex::DexFile::new(DexBytes::Resident(bytes))?;
        let dex = raw.dex();
        let h = dex.header();
        if h.magic[7] != 0 || !matches!(h.version(), 35 | 37..=40) {
            return Err(invalid(format!("unsupported DEX version {}", h.version())));
        }
        if h.file_size as usize != raw.bytes().len() || h.header_size != 112 {
            return Err(invalid("inconsistent DEX header or length"));
        }
        validate_tables(h, 112, raw.bytes().len(), false)?;
        if h.map_off != 0 {
            dex.map()?;
        }
        let classes = classes(&dex)?;
        Ok(Self {
            header: h.clone(),
            backing: Arc::new(raw),
            paged: None,
            secondary: OnceLock::new(),
            format,
            classes,
        })
    }
    pub fn format(&self) -> DexFormat {
        self.format
    }
    /// The logical header. For CompactDEX this describes the normalized view.
    pub fn header(&self) -> &Header {
        &self.header
    }
    pub fn view(&self) -> Dex<'_> {
        match self.format {
            DexFormat::Container { header_offset, .. } if header_offset != 0 => self
                .secondary
                .get_or_init(|| {
                    let bytes = asc_dex::container::normalize_dex041_logical(
                        self.backing.bytes(),
                        header_offset as usize,
                    );
                    asc_dex::DexFile::new(bytes.into_owned())
                        .expect("validated immutable DEX header")
                })
                .dex(),
            _ => self.backing.dex(),
        }
    }
    // All logical 041 headers in an APK entry share one physical image.
    fn page_out(files: &mut [Self]) -> Result<()> {
        use std::io::Write;
        let Some(first) = files.first() else {
            return Ok(());
        };
        let mut file = tempfile::tempfile()?;
        file.write_all(first.backing.bytes())?;
        let file = Arc::new(file);
        let backing = DexBytes::mapped(&file)?;
        for logical in files {
            logical.backing = Arc::clone(&backing);
            logical.paged = Some(Arc::clone(&file));
        }
        Ok(())
    }

    // A short-lived view releases faulted pages and any secondary 041
    // normalization as soon as a batch or owner lookup finishes.
    fn scoped(&self) -> Result<Self> {
        let backing = match &self.paged {
            None => Arc::clone(&self.backing),
            Some(file) => DexBytes::mapped(file)?,
        };
        Ok(Self {
            backing,
            paged: None,
            header: self.header.clone(),
            classes: Arc::clone(&self.classes),
            format: self.format,
            secondary: OnceLock::new(),
        })
    }
    pub fn classes(&self) -> &[DexClass] {
        &self.classes
    }
    pub fn members(&self, class_index: u32) -> Result<ClassData> {
        let dex = self.view();
        let def = dex.class_def(class_index)?;
        if def.class_data_off == 0 {
            return Ok(ClassData::default());
        }
        Ok(dex.class_data(def.class_data_off)?)
    }
    pub fn code(&self, offset: u32) -> Result<CodeItem<'_>> {
        let code = self.view().code_item(offset)?;
        if code.ins_size > code.registers_size
            || code.tries.iter().any(|t| {
                code.handler_for(t).is_none()
                    || t.start_addr as u64 + t.insn_count as u64 > code.insns_size() as u64
            })
            || code.handlers.iter().any(|h| {
                h.catches.iter().any(|(id, pc)| {
                    *id >= self.header().type_ids.size || *pc as usize >= code.insns_size()
                }) || h
                    .catch_all_addr
                    .is_some_and(|pc| pc as usize >= code.insns_size())
            })
        {
            return Err(invalid("invalid code item registers or catch handlers"));
        }
        Ok(code)
    }
    pub fn debug_info(&self, code: &CodeItem<'_>) -> Result<Option<DebugInfo>> {
        if code.debug_info_off == 0 {
            return Ok(None);
        }
        Ok(Some(
            DebugInfo::parse(self.backing.bytes(), code.debug_info_off as usize)?.0,
        ))
    }
    pub fn smali(&self, class_index: u32) -> Result<String> {
        Ok(asc_smali::disassemble_class_def(
            &self.view(),
            class_index,
            asc_smali::Options::debug_info(true),
        )?)
    }
    pub fn analyze(&self) -> Result<DexAnalysis<'_>> {
        DexAnalysis::new(self)
    }
}

/// Decode in program order. The decoder uses byte offsets. Branch operands
/// and the Dalvik debug/exception tables are measured in 16-bit code units.
pub fn instructions(code: &CodeItem<'_>) -> Result<Vec<dalvik::Instruction>> {
    let mut pc = 0;
    let mut result = Vec::new();
    while pc < code.insns.len() {
        let insn = dalvik::Instruction::decode(code.insns, pc)
            .ok_or_else(|| invalid(format!("invalid instruction at DEX pc {}", pc / 2)))?;
        use dalvik::verify::*;
        let flags = insn.opcode.verify;
        let bad_reg = |reg: i64, normal: u32, wide: u32| {
            (flags & normal != 0 && reg >= i64::from(code.registers_size))
                || (flags & wide != 0 && reg >= i64::from(code.registers_size) - 1)
        };
        if insn.regs_truncated()
            || insn.regs.iter().any(|r| *r >= code.registers_size)
            || bad_reg(insn.a, VERIFY_REG_A, VERIFY_REG_A_WIDE)
            || bad_reg(insn.b, VERIFY_REG_B, VERIFY_REG_B_WIDE)
            || bad_reg(insn.c, VERIFY_REG_C, VERIFY_REG_C_WIDE)
            || (matches!(
                insn.opcode.format,
                dalvik::Format::K3rc | dalvik::Format::K4rcc
            ) && insn.a != 0
                && insn.c + insn.a > i64::from(code.registers_size))
        {
            return Err(invalid(format!(
                "invalid register list at DEX pc {}",
                pc / 2
            )));
        }
        pc += insn.byte_len();
        result.push(insn);
    }
    let at = |pc: usize| {
        result
            .binary_search_by_key(&pc, |i| i.pc)
            .ok()
            .map(|index| &result[index])
    };
    for insn in &result {
        if !(insn.opcode.is_branch() || insn.opcode.references_payload()) {
            continue;
        }
        let destination = insn
            .target()
            .and_then(at)
            .ok_or_else(|| invalid("branch outside instruction boundaries"))?;
        use dalvik::PayloadKind;
        let expected = match insn.opcode.value {
            0x26 => Some(PayloadKind::FillArrayData),
            0x2b => Some(PayloadKind::PackedSwitch),
            0x2c => Some(PayloadKind::SparseSwitch),
            _ => None,
        };
        if destination.payload != expected || (expected.is_some() && destination.pc % 4 != 0) {
            return Err(invalid("mismatched or unaligned Dalvik payload"));
        }
    }
    Ok(result)
}
