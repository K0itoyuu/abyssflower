use super::{invalid, DexFile};
use crate::archive::ArchiveReader;
use crate::decompiler::{enforce_size, read_limited, read_sized, zip_io_error};
use crate::{DecompileOptions, Result};
use std::{collections::BTreeMap, fs::File, path::Path};

pub(super) struct Apk {
    zip: zip::ZipArchive<ArchiveReader>,
    remaining: u64,
    entry_limit: u64,
}

impl Apk {
    pub fn open(path: &Path, options: &DecompileOptions) -> Result<Self> {
        let file = File::open(path)?;
        enforce_size(file.metadata()?.len(), options.max_archive_size)?;
        Ok(Self {
            zip: zip::ZipArchive::new(ArchiveReader::new(file)?).map_err(zip_io_error)?,
            remaining: options.max_archive_size,
            entry_limit: options.max_archive_entry_size,
        })
    }
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.zip.file_names()
    }
    pub fn read(&mut self, name: &str) -> Result<Vec<u8>> {
        let entry = self.zip.by_name(name).map_err(zip_io_error)?;
        let limit = self.entry_limit.min(self.remaining);
        let size = entry.size();
        let data = read_sized(entry, size, limit)?;
        self.remaining -= data.len() as u64;
        Ok(data)
    }
}

fn dex_number(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix("classes")?.strip_suffix(".dex")?;
    if suffix.is_empty() {
        return Some(1);
    }
    if suffix.starts_with('0') || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok().filter(|n| *n >= 2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClassLocation {
    pub dex_id: usize,
    pub class_index: u32,
}

/// Index by binary name, never by file-local type, field or method ID.
pub struct DexRepository {
    pub(super) files: Vec<DexFile>,
    index: BTreeMap<String, ClassLocation>,
}

impl DexRepository {
    pub fn new(files: Vec<DexFile>) -> Result<Self> {
        let mut index = BTreeMap::new();
        for (dex_id, file) in files.iter().enumerate() {
            for class in file.classes() {
                if index
                    .insert(
                        class.name().to_owned(),
                        ClassLocation {
                            dex_id,
                            class_index: class.index,
                        },
                    )
                    .is_some()
                {
                    return Err(invalid(format!(
                        "duplicate DEX definition {}",
                        class.descriptor
                    )));
                }
            }
        }
        Ok(Self { files, index })
    }
    /// Index all logical DEX files in one physical DEX or CompactDEX input.
    pub fn parse(bytes: impl Into<Vec<u8>>) -> Result<Self> {
        Self::new(DexFile::parse_all(bytes)?)
    }
    pub fn open(path: impl AsRef<Path>, options: &DecompileOptions) -> Result<Self> {
        let path = path.as_ref();
        let mut file = File::open(path)?;
        let mut magic = [0u8; 4];
        std::io::Read::read_exact(&mut file, &mut magic)?;
        if magic == *b"dex\n" || magic == *b"cdex" {
            Self::from_dex(path, options)
        } else if magic.starts_with(b"PK") {
            Self::from_apk(path, options)
        } else {
            Err(invalid("expected DEX, CompactDEX or APK input"))
        }
    }
    pub fn from_apk(path: impl AsRef<Path>, options: &DecompileOptions) -> Result<Self> {
        let mut archive = Apk::open(path.as_ref(), options)?;
        let mut entries = archive
            .names()
            .filter_map(|n| Some((dex_number(n)?, n.to_owned())))
            .collect::<Vec<_>>();
        entries.sort_unstable();
        if entries.is_empty() {
            return Err(invalid("APK contains no classes*.dex"));
        }
        let mut files = Vec::new();
        for (_, name) in entries {
            let mut parsed = DexFile::parse_all(archive.read(&name)?)?;
            if options.low_memory {
                DexFile::page_out(&mut parsed)?;
            }
            files.extend(parsed);
        }
        Self::new(files)
    }
    /// Load separate CompactDex main and shared data sections under one input limit.
    pub fn from_compact(
        main: impl AsRef<Path>,
        shared: impl AsRef<Path>,
        options: &DecompileOptions,
    ) -> Result<Self> {
        let main = read_limited(File::open(main)?, options.max_class_size)?;
        let remaining = options.max_class_size - main.len() as u64;
        let data = read_limited(File::open(shared)?, remaining)?;
        Self::new(vec![DexFile::parse_compact(&main, &data)?])
    }
    pub fn from_dex(path: impl AsRef<Path>, options: &DecompileOptions) -> Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        Self::parse(read_sized(file, size, options.max_class_size)?)
    }
    pub fn files(&self) -> &[DexFile] {
        &self.files
    }
    pub fn class_names(&self) -> impl Iterator<Item = &str> {
        self.index.keys().map(String::as_str)
    }
    pub fn find(&self, name: &str) -> Option<ClassLocation> {
        let name = name
            .strip_prefix('L')
            .and_then(|s| s.strip_suffix(';'))
            .unwrap_or(name);
        if name.contains('.') {
            self.index.get(&name.replace('.', "/")).copied()
        } else {
            self.index.get(name).copied()
        }
    }
    /// Resolve a field by its declaring class and descriptor across DEX files.
    pub fn resolve_field(
        &self,
        owner: &str,
        name: &str,
        descriptor: &str,
    ) -> Result<Option<(usize, u32)>> {
        let Some(loc) = self.find(owner) else {
            return Ok(None);
        };
        let file = self.files[loc.dex_id].scoped()?;
        let dex = file.view();
        for field in file.members(loc.class_index)?.fields() {
            let id = dex.field_id(field.field_idx)?;
            if dex.string(id.name_idx)? == name
                && dex.type_descriptor(id.type_idx.into())? == descriptor
            {
                return Ok(Some((loc.dex_id, field.field_idx)));
            }
        }
        Ok(None)
    }
    /// Resolve a cross-DEX reference, including overloads, against its declaring class.
    pub fn resolve_method(
        &self,
        owner: &str,
        name: &str,
        descriptor: &str,
    ) -> Result<Option<(usize, u32)>> {
        let Some(loc) = self.find(owner) else {
            return Ok(None);
        };
        let file = self.files[loc.dex_id].scoped()?;
        let dex = file.view();
        for method in file.members(loc.class_index)?.methods() {
            let id = dex.method_id(method.method_idx)?;
            if dex.string(id.name_idx)? == name
                && dex.proto_descriptor(id.proto_idx.into())? == descriptor
            {
                return Ok(Some((loc.dex_id, method.method_idx)));
            }
        }
        Ok(None)
    }
}
