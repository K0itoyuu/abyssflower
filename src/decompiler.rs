//! High-level, resource-bounded decompilation API shared by every frontend.

use std::fs::File;
use std::io::{Read, Take};
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::archive::ArchiveReader;
use crate::classfile::ClassFile;
use crate::codegen::render_class;
use crate::error::{DecompileError, Result};
use crate::kotlin::writer::{
    is_kotlin_class, render_kotlin_group_into, try_render_kotlin_class, KotlinGroupContext,
};

pub const DEFAULT_MAX_CLASS_SIZE: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MAX_ARCHIVE_SIZE: u64 = 512 * 1024 * 1024;
pub const DEFAULT_MAX_ARCHIVE_ENTRY_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecompileLanguage {
    Auto,
    Java,
    Kotlin,
    Smali,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticLevel {
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecompileDiagnostic {
    pub level: DiagnosticLevel,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct DecompileOptions {
    pub language: DecompileLanguage,
    /// Page APK DEX entries from private temporary files during decompilation.
    pub low_memory: bool,
    pub max_class_size: u64,
    pub max_archive_size: u64,
    pub max_archive_entry_size: u64,
}

impl Default for DecompileOptions {
    fn default() -> Self {
        Self {
            language: DecompileLanguage::Auto,
            low_memory: false,
            max_class_size: DEFAULT_MAX_CLASS_SIZE,
            max_archive_size: DEFAULT_MAX_ARCHIVE_SIZE,
            max_archive_entry_size: DEFAULT_MAX_ARCHIVE_ENTRY_SIZE,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DecompileOutput {
    pub source: String,
    pub language: DecompileLanguage,
    pub class_name: String,
    pub diagnostics: Vec<DecompileDiagnostic>,
}

#[derive(Debug, Clone, Default)]
pub struct Decompiler {
    options: DecompileOptions,
}

impl Decompiler {
    pub fn new(options: DecompileOptions) -> Self {
        Self { options }
    }

    pub fn options(&self) -> &DecompileOptions {
        &self.options
    }

    pub fn decompile_bytes(&self, bytes: &[u8]) -> Result<DecompileOutput> {
        enforce_size(bytes.len() as u64, self.options.max_class_size)?;
        let class = ClassFile::parse(bytes)?;
        validate_class_name(&class.this_class)?;
        self.decompile_class(&class)
    }

    pub fn decompile_file(&self, path: impl AsRef<Path>) -> Result<DecompileOutput> {
        let file = File::open(path)?;
        enforce_size(file.metadata()?.len(), self.options.max_class_size)?;
        let bytes = read_limited(file, self.options.max_class_size)?;
        self.decompile_bytes(&bytes)
    }

    pub fn decompile_kotlin_files(&self, paths: &[PathBuf]) -> Result<Vec<DecompileOutput>> {
        let classes = paths
            .par_iter()
            .map(|path| self.read_class_file(path))
            .collect::<Result<Vec<_>>>()?;
        let mut outputs = Vec::new();
        self.render_kotlin_classes_into(&classes, true, &mut |output| {
            outputs.push(output);
            Ok(())
        })?;
        Ok(outputs)
    }

    pub fn decompile_paths(&self, paths: &[PathBuf]) -> Result<Vec<DecompileOutput>> {
        let mut outputs = Vec::new();
        self.decompile_paths_into(paths, |output| {
            outputs.push(output);
            Ok(())
        })?;
        outputs.sort_unstable_by(|left, right| left.class_name.cmp(&right.class_name));
        Ok(outputs)
    }

    /// Emit bounded batches of Java outputs, followed by related Kotlin units.
    /// The callback can stop processing by returning an error. Already emitted
    /// outputs remain available if a later input or callback fails.
    pub fn decompile_paths_into(
        &self,
        paths: &[PathBuf],
        mut emit: impl FnMut(DecompileOutput) -> Result<()>,
    ) -> Result<()> {
        let mut class_paths = Vec::new();
        for path in paths {
            let metadata = std::fs::symlink_metadata(path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                collect_class_paths(path, &mut class_paths)?;
            } else if metadata.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension == "class")
            {
                class_paths.push(path.clone());
            }
        }
        class_paths.sort_unstable();
        let mut kotlin = Vec::new();
        for batch in class_paths.chunks(batch_size()) {
            let classes = batch
                .par_iter()
                .map(|path| self.read_class_file(path))
                .collect::<Result<Vec<_>>>()?;
            self.render_batch(classes, &mut kotlin, &mut emit)?;
        }
        self.render_kotlin_classes_into(
            &kotlin,
            self.options.language == DecompileLanguage::Kotlin,
            &mut emit,
        )
    }

    pub fn decompile_directory(&self, path: impl AsRef<Path>) -> Result<Vec<DecompileOutput>> {
        self.decompile_paths(&[path.as_ref().to_path_buf()])
    }

    pub fn decompile_jar(&self, jar_path: impl AsRef<Path>) -> Result<Vec<DecompileOutput>> {
        let mut outputs = Vec::new();
        self.decompile_jar_into(jar_path, |output| {
            outputs.push(output);
            Ok(())
        })?;
        outputs.sort_unstable_by(|left, right| left.class_name.cmp(&right.class_name));
        Ok(outputs)
    }

    /// Inflate and parse independent archive entries in bounded parallel
    /// batches. Only Kotlin classes remain resident for cross-class recovery.
    pub fn decompile_jar_into(
        &self,
        jar_path: impl AsRef<Path>,
        mut emit: impl FnMut(DecompileOutput) -> Result<()>,
    ) -> Result<()> {
        let file = File::open(jar_path)?;
        enforce_size(file.metadata()?.len(), self.options.max_archive_size)?;
        let mut archive = zip::ZipArchive::new(ArchiveReader::new(file)?).map_err(zip_io_error)?;
        let mut batch = Vec::with_capacity(batch_size());
        let mut batch_bytes = 0;
        let mut kotlin = Vec::new();
        for index in 0..archive.len() {
            if !archive
                .name_for_index(index)
                .is_some_and(|name| name.ends_with(".class"))
            {
                continue;
            }
            let entry = archive.by_index_raw(index).map_err(zip_io_error)?;
            if entry.is_dir() || !entry.name().ends_with(".class") {
                continue;
            }
            enforce_size(entry.size(), self.options.max_archive_entry_size)?;
            enforce_size(entry.size(), self.options.max_class_size)?;
            let size = entry.size();
            drop(entry);
            if !batch.is_empty()
                && (batch.len() == batch_size() || batch_bytes + size > 8 * 1024 * 1024)
            {
                self.render_archive_batch(&archive, &batch, &mut kotlin, &mut emit)?;
                batch.clear();
                batch_bytes = 0;
            }
            batch.push(index);
            batch_bytes += size;
        }
        self.render_archive_batch(&archive, &batch, &mut kotlin, &mut emit)?;
        self.render_kotlin_classes_into(
            &kotlin,
            self.options.language == DecompileLanguage::Kotlin,
            &mut emit,
        )
    }

    fn render_archive_batch(
        &self,
        archive: &zip::ZipArchive<ArchiveReader>,
        batch: &[usize],
        kotlin: &mut Vec<ClassFile>,
        emit: &mut impl FnMut(DecompileOutput) -> Result<()>,
    ) -> Result<()> {
        let limit = self
            .options
            .max_archive_entry_size
            .min(self.options.max_class_size);
        let classes = batch
            .par_iter()
            .map_init(
                || archive.clone(),
                |reader, index| {
                    let entry = reader.by_index(*index).map_err(zip_io_error)?;
                    parse_class(&read_limited(entry, limit)?)
                },
            )
            .collect::<Result<Vec<_>>>()?;
        self.render_batch(classes, kotlin, emit)
    }

    fn render_batch(
        &self,
        classes: Vec<ClassFile>,
        kotlin: &mut Vec<ClassFile>,
        emit: &mut impl FnMut(DecompileOutput) -> Result<()>,
    ) -> Result<()> {
        let mut java = Vec::new();
        for class in classes {
            let kotlin_implementation = class
                .source_file()
                .is_some_and(|source| source.ends_with(".kt") || source.ends_with(".kts"));
            if self.options.language == DecompileLanguage::Kotlin
                || (self.options.language == DecompileLanguage::Auto
                    && (is_kotlin_class(&class) || class.is_synthetic() || kotlin_implementation))
            {
                kotlin.push(class);
            } else {
                java.push(class);
            }
        }
        let outputs = java
            .into_par_iter()
            .map(|class| self.decompile_class(&class))
            .collect::<Result<Vec<_>>>()?;
        for output in outputs {
            emit(output)?;
        }
        Ok(())
    }

    fn render_kotlin_classes_into(
        &self,
        classes: &[ClassFile],
        require_metadata: bool,
        emit: &mut impl FnMut(DecompileOutput) -> Result<()>,
    ) -> Result<()> {
        if classes.is_empty() {
            return Ok(());
        }
        let context = KotlinGroupContext::new(classes);
        if require_metadata
            && classes
                .iter()
                .any(|class| context.metadata(&class.this_class).is_none())
        {
            return Err(DecompileError::InvalidKotlinMetadata);
        }
        render_kotlin_group_into(classes, &context, |unit| {
            validate_class_name(&unit.class_name)?;
            let diagnostics = source_diagnostics(&unit.source);
            emit(DecompileOutput {
                source: unit.source,
                language: DecompileLanguage::Kotlin,
                class_name: unit.class_name,
                diagnostics,
            })
        })?;
        for class in classes
            .iter()
            .filter(|class| context.metadata(&class.this_class).is_none())
        {
            let source = render_class(class);
            let mut diagnostics = Vec::new();
            if is_kotlin_class(class) {
                diagnostics.push(DecompileDiagnostic {
                    level: DiagnosticLevel::Warning,
                    message: "Kotlin metadata was invalid; emitted Java instead".into(),
                });
            }
            diagnostics.extend(source_diagnostics(&source));
            emit(DecompileOutput {
                source,
                language: DecompileLanguage::Java,
                class_name: class.this_class.clone(),
                diagnostics,
            })?;
        }
        Ok(())
    }

    fn read_class_file(&self, path: &Path) -> Result<ClassFile> {
        let file = File::open(path)?;
        enforce_size(file.metadata()?.len(), self.options.max_class_size)?;
        let bytes = read_limited(file, self.options.max_class_size)?;
        parse_class(&bytes)
    }

    pub fn decompile_jar_entry(
        &self,
        jar_path: impl AsRef<Path>,
        entry_path: &str,
    ) -> Result<DecompileOutput> {
        let file = File::open(jar_path)?;
        enforce_size(file.metadata()?.len(), self.options.max_archive_size)?;
        let mut archive = zip::ZipArchive::new(ArchiveReader::new(file)?).map_err(zip_io_error)?;
        let entry = archive
            .by_name(entry_path)
            .map_err(|_| DecompileError::JarEntryNotFound(entry_path.to_owned()))?;
        enforce_size(entry.size(), self.options.max_archive_entry_size)?;
        enforce_size(entry.size(), self.options.max_class_size)?;
        let bytes = read_limited(
            entry,
            self.options
                .max_archive_entry_size
                .min(self.options.max_class_size),
        )?;
        self.decompile_bytes(&bytes)
    }

    pub fn decompile_class(&self, class: &ClassFile) -> Result<DecompileOutput> {
        let mut diagnostics = Vec::new();
        let kotlin = is_kotlin_class(class);
        let (source, language) = match self.options.language {
            DecompileLanguage::Smali => {
                return Err(DecompileError::Android(
                    "Smali output requires DEX or APK input".into(),
                ))
            }
            DecompileLanguage::Java => (render_class(class), DecompileLanguage::Java),
            DecompileLanguage::Kotlin => (
                try_render_kotlin_class(class).ok_or(DecompileError::InvalidKotlinMetadata)?,
                DecompileLanguage::Kotlin,
            ),
            DecompileLanguage::Auto if kotlin => match try_render_kotlin_class(class) {
                Some(source) => (source, DecompileLanguage::Kotlin),
                None => {
                    diagnostics.push(DecompileDiagnostic {
                        level: DiagnosticLevel::Warning,
                        message: "Kotlin metadata was invalid; emitted Java instead".into(),
                    });
                    (render_class(class), DecompileLanguage::Java)
                }
            },
            DecompileLanguage::Auto => (render_class(class), DecompileLanguage::Java),
        };
        diagnostics.extend(source_diagnostics(&source));
        Ok(DecompileOutput {
            source,
            language,
            class_name: class.this_class.clone(),
            diagnostics,
        })
    }
}

fn batch_size() -> usize {
    rayon::current_num_threads().clamp(1, 16) * 2
}

fn parse_class(bytes: &[u8]) -> Result<ClassFile> {
    let class = ClassFile::parse(bytes)?;
    validate_class_name(&class.this_class)?;
    Ok(class)
}

fn collect_class_paths(root: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_class_paths(&path, paths)?;
        } else if file_type.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension == "class")
        {
            paths.push(path);
        }
    }
    Ok(())
}

pub(crate) fn zip_io_error(error: zip::result::ZipError) -> DecompileError {
    std::io::Error::new(std::io::ErrorKind::InvalidData, error).into()
}

pub(crate) fn source_diagnostics(source: &str) -> Vec<DecompileDiagnostic> {
    let has_opaque = source.contains("/*opaque") || source.contains("/* opaque");
    let has_unresolved = [
        "/*?*/",
        "/* ? */",
        "/*switch_expr*/",
        "/* no branch */",
        "/* expr */",
        "/* collection */",
    ]
    .iter()
    .any(|placeholder| source.contains(placeholder));

    if has_opaque || has_unresolved {
        let message = if has_opaque {
            "Stack simulation produced opaque expressions; output is partial"
        } else {
            "Stack or control-flow simulation left unresolved expressions; output is partial"
        };
        vec![DecompileDiagnostic {
            level: DiagnosticLevel::Warning,
            message: message.into(),
        }]
    } else {
        Vec::new()
    }
}

pub fn validate_class_name(name: &str) -> Result<()> {
    let invalid_component = |part: &str| {
        let device_stem = part
            .split_once('.')
            .map_or(part, |(stem, _)| stem)
            .to_ascii_uppercase();
        let reserved_device = matches!(
            device_stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        );
        part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with([' ', '.'])
            || part
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
            || reserved_device
    };
    let invalid = name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\\')
        || name.contains(':')
        || name.split('/').any(invalid_component);
    if invalid {
        Err(DecompileError::InvalidClassName(name.to_owned()))
    } else {
        Ok(())
    }
}

pub(crate) fn enforce_size(actual: u64, limit: u64) -> Result<()> {
    if actual > limit {
        Err(DecompileError::InputTooLarge { actual, limit })
    } else {
        Ok(())
    }
}

pub(crate) fn read_limited(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    read_sized(reader, 0, limit)
}

/// A size hint never replaces the limit on the actual number of bytes read.
pub(crate) fn read_sized(reader: impl Read, size: u64, limit: u64) -> Result<Vec<u8>> {
    enforce_size(size, limit)?;
    let mut reader: Take<_> = reader.take(limit.saturating_add(1));
    let mut bytes = Vec::new();
    let capacity = usize::try_from(size).map_err(std::io::Error::other)?;
    bytes
        .try_reserve_exact(capacity)
        .map_err(std::io::Error::other)?;
    reader.read_to_end(&mut bytes)?;
    enforce_size(bytes.len() as u64, limit)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "abyssflower-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn rejects_unsafe_class_names() {
        for name in [
            "",
            "/Foo",
            "Foo/",
            "../Foo",
            "pkg/../Foo",
            "pkg/.. /Foo",
            "pkg/Foo./Bar",
            "pkg/NUL",
            "pkg/con.txt",
            "pkg/Foo?Bar",
            "pkg/Foo\0Bar",
            "C:\\Foo",
        ] {
            assert!(validate_class_name(name).is_err(), "accepted {name:?}");
        }
        assert!(validate_class_name("pkg/Foo$Inner").is_ok());
    }

    #[test]
    fn enforces_archive_and_uncompressed_entry_limits() {
        let path = temp_path("limits.jar");
        let file = File::create(&path).unwrap();
        let mut archive = zip::ZipWriter::new(file);
        archive
            .start_file(
                "fixture/ControlFlowFixture.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        archive
            .write_all(include_bytes!(
                "../tests/java_classes/fixture/ControlFlowFixture.class"
            ))
            .unwrap();
        archive.finish().unwrap();

        let archive_limited = Decompiler::new(DecompileOptions {
            max_archive_size: 1,
            ..DecompileOptions::default()
        });
        assert!(matches!(
            archive_limited.decompile_jar_entry(&path, "fixture/ControlFlowFixture.class"),
            Err(DecompileError::InputTooLarge { limit: 1, .. })
        ));

        let entry_limited = Decompiler::new(DecompileOptions {
            max_archive_entry_size: 1,
            ..DecompileOptions::default()
        });
        assert!(matches!(
            entry_limited.decompile_jar_entry(&path, "fixture/ControlFlowFixture.class"),
            Err(DecompileError::InputTooLarge { limit: 1, .. })
        ));
        assert!(matches!(
            entry_limited.decompile_jar(&path),
            Err(DecompileError::InputTooLarge { limit: 1, .. })
        ));

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn decompiles_complete_archive_and_directory() {
        let jar_path = temp_path("complete.jar");
        let file = File::create(&jar_path).unwrap();
        let mut archive = zip::ZipWriter::new(file);
        for (name, bytes) in [
            (
                "fixture/ControlFlowFixture.class",
                include_bytes!("../tests/java_classes/fixture/ControlFlowFixture.class").as_slice(),
            ),
            (
                "fixture/WriterEdgeFixture.class",
                include_bytes!("../tests/java_classes/fixture/WriterEdgeFixture.class").as_slice(),
            ),
        ] {
            archive
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(bytes).unwrap();
        }
        archive.finish().unwrap();

        let decompiler = Decompiler::new(DecompileOptions {
            language: DecompileLanguage::Java,
            ..DecompileOptions::default()
        });
        let archive_outputs = decompiler.decompile_jar(&jar_path).unwrap();
        assert_eq!(archive_outputs.len(), 2);
        assert_eq!(archive_outputs[0].class_name, "fixture/ControlFlowFixture");
        assert_eq!(archive_outputs[1].class_name, "fixture/WriterEdgeFixture");

        let directory_outputs = decompiler
            .decompile_directory("tests/java_classes")
            .unwrap();
        assert!(directory_outputs
            .iter()
            .any(|output| output.class_name == "fixture/ControlFlowFixture"));
        assert!(directory_outputs
            .iter()
            .any(|output| output.class_name == "fixture/WriterEdgeFixture"));
        std::fs::remove_file(jar_path).unwrap();
    }

    #[test]
    fn reports_partial_output_placeholders() {
        let opaque = source_diagnostics("return /*opaque opcode=0xff @1*/;");
        assert_eq!(opaque.len(), 1);
        assert!(opaque[0].message.contains("opaque"));
        assert!(opaque[0].message.contains("partial"));

        let unresolved = source_diagnostics("when (/* expr */) {}");
        assert_eq!(unresolved.len(), 1);
        assert!(unresolved[0].message.contains("unresolved"));

        assert!(source_diagnostics("return value;").is_empty());
    }
}
