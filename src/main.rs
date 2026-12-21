use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use abyssflower_lib::{
    DecompileLanguage, DecompileOptions, DecompileOutput, Decompiler, Result,
    DEFAULT_MAX_ARCHIVE_ENTRY_SIZE, DEFAULT_MAX_ARCHIVE_SIZE, DEFAULT_MAX_CLASS_SIZE,
};
use clap::{ArgGroup, Parser};

#[derive(Debug, Parser)]
#[command(version, about, arg_required_else_help = true)]
#[command(group(ArgGroup::new("language").args(["java", "kotlin", "auto", "smali"]).multiple(false)))]
struct Cli {
    /// Class files, directories, a DEX, CompactDEX or an APK to decompile.
    #[arg(value_name = "INPUT", num_args = 0.., conflicts_with = "jar")]
    files: Vec<PathBuf>,

    /// Write sources below this directory instead of stdout.
    #[arg(short = 'o', long, value_name = "DIR")]
    output: Option<PathBuf>,

    /// Force Java output.
    #[arg(long, conflicts_with = "mcp")]
    java: bool,

    /// Force Kotlin output; invalid or absent metadata is an error.
    #[arg(long, conflicts_with = "mcp")]
    kotlin: bool,

    /// Auto-detect Kotlin metadata and otherwise emit Java.
    #[arg(long, conflicts_with = "mcp")]
    auto: bool,

    /// Decompile a JAR/ZIP archive, or one entry when --entry is provided.
    #[arg(long, value_name = "JAR")]
    jar: Option<PathBuf>,

    /// Optional internal .class path used with --jar.
    #[arg(long, value_name = "ENTRY", requires = "jar")]
    entry: Option<String>,

    /// Maximum class, DEX or combined CompactDEX input size in bytes.
    #[arg(long, default_value_t = DEFAULT_MAX_CLASS_SIZE, conflicts_with = "mcp")]
    max_class_size: u64,

    /// Maximum JAR/ZIP file size in bytes.
    #[arg(long, default_value_t = DEFAULT_MAX_ARCHIVE_SIZE, conflicts_with = "mcp")]
    max_archive_size: u64,

    /// Maximum uncompressed JAR entry size in bytes.
    #[arg(
        long,
        default_value_t = DEFAULT_MAX_ARCHIVE_ENTRY_SIZE,
        conflicts_with = "mcp"
    )]
    max_archive_entry_size: u64,

    /// Supply the separate shared data section of a CompactDEX file.
    #[arg(long, value_name="FILE", requires="files", conflicts_with_all=["jar","resources","mcp"])]
    cdex_data: Option<PathBuf>,

    /// Emit Dalvik disassembly for a DEX, CompactDEX or APK.
    #[arg(long, conflicts_with = "mcp")]
    smali: bool,

    /// Page APK bytecode through temporary files to reduce peak memory.
    #[arg(long, requires = "files", conflicts_with_all = ["mcp", "jar", "resources", "cdex_data"])]
    low_memory: bool,

    /// List the classes of one DEX, CompactDEX or APK.
    #[arg(long, conflicts_with_all=["mcp","language","class","output","resources","jar"])]
    list_classes: bool,

    /// Select a class by descriptor, dotted or slash-separated name.
    #[arg(long, conflicts_with_all=["mcp","resources","jar"])]
    class: Option<String>,

    /// Decode an APK's manifest, resource XML and resource table.
    #[arg(long, conflicts_with_all=["mcp","language","jar"])]
    resources: bool,

    /// Start the MCP server over stdio.
    #[arg(long, conflicts_with_all = ["files", "jar", "entry", "output"])]
    mcp: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if cli.mcp {
        #[cfg(feature = "mcp")]
        {
            let runtime = match tokio::runtime::Runtime::new() {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("Error: failed to create async runtime: {error}");
                    return ExitCode::FAILURE;
                }
            };
            runtime.block_on(abyssflower_lib::mcp::run_mcp_server());
            return ExitCode::SUCCESS;
        }
        #[cfg(not(feature = "mcp"))]
        {
            eprintln!("Error: this binary was built without MCP support");
            return ExitCode::FAILURE;
        }
    }

    let language = if cli.smali {
        DecompileLanguage::Smali
    } else if cli.java {
        DecompileLanguage::Java
    } else if cli.kotlin {
        DecompileLanguage::Kotlin
    } else {
        DecompileLanguage::Auto
    };
    let decompiler = Decompiler::new(DecompileOptions {
        language,
        low_memory: cli.low_memory,
        max_class_size: cli.max_class_size,
        max_archive_size: cli.max_archive_size,
        max_archive_entry_size: cli.max_archive_entry_size,
    });
    let mut writer = match OutputWriter::new(cli.output.as_deref()) {
        Ok(writer) => writer,
        Err(error) => {
            eprintln!("Error: could not open output directory: {error}");
            return ExitCode::FAILURE;
        }
    };

    let android = cli.files.iter().any(|p| {
        matches!(
            p.extension()
                .and_then(|s| s.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("dex" | "cdex" | "apk")
        )
    });
    if android
        || cli.low_memory
        || cli.cdex_data.is_some()
        || cli.smali
        || cli.list_classes
        || cli.class.is_some()
        || cli.resources
    {
        let [path] = cli.files.as_slice() else {
            eprintln!("Error: specify a single DEX, CompactDEX or APK");
            return ExitCode::from(2);
        };
        let apk = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("apk"));
        if cli.low_memory && !apk {
            eprintln!("Error: --low-memory requires an APK");
            return ExitCode::from(2);
        }
        if !android || (cli.resources && !apk) {
            eprintln!("Error: expected DEX, CompactDEX or APK input (--resources requires APK)");
            return ExitCode::from(2);
        }
        return match android_input(&cli, path, &decompiler, &mut writer) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let mut failed = false;
    if let Some(jar) = &cli.jar {
        if let Some(entry) = &cli.entry {
            match decompiler.decompile_jar_entry(jar, entry) {
                Ok(output) => {
                    if let Err(error) = writer.emit(&output, Some(entry)) {
                        eprintln!("Error: could not write output: {error}");
                        failed = true;
                    }
                }
                Err(error) => {
                    eprintln!("Error: {}!{}: {error}", jar.display(), entry);
                    failed = true;
                }
            }
        } else {
            if cli.output.is_none() {
                eprintln!("Error: --output is required when decompiling a complete archive");
                return ExitCode::from(2);
            }
            match decompiler.decompile_jar_into(jar, |output| {
                if let Err(error) = writer.emit(&output, None) {
                    eprintln!(
                        "Error: could not write output for {}: {error}",
                        output.class_name
                    );
                    failed = true;
                }
                Ok(())
            }) {
                Ok(()) => {}
                Err(error) => {
                    eprintln!("Error: {}: {error}", jar.display());
                    failed = true;
                }
            }
        }
    } else {
        if cli.files.is_empty() {
            eprintln!("Error: provide at least one INPUT or use --jar");
            return ExitCode::from(2);
        }
        let contains_directory = cli.files.iter().any(|path| path.is_dir());
        if contains_directory && cli.output.is_none() {
            eprintln!("Error: --output is required when decompiling a directory");
            return ExitCode::from(2);
        }
        if cli.files.len() > 1 || contains_directory {
            match decompiler.decompile_paths_into(&cli.files, |output| {
                if let Err(error) = writer.emit(&output, None) {
                    eprintln!(
                        "Error: could not write output for {}: {error}",
                        output.class_name
                    );
                    failed = true;
                }
                Ok(())
            }) {
                Ok(()) => {}
                Err(error) => {
                    eprintln!("Error: could not decompile inputs: {error}");
                    failed = true;
                }
            }
        } else {
            for path in &cli.files {
                match decompiler.decompile_file(path) {
                    Ok(output) => {
                        if let Err(error) = writer.emit(&output, path.to_str()) {
                            eprintln!(
                                "Error: could not write output for {}: {error}",
                                path.display()
                            );
                            failed = true;
                        }
                    }
                    Err(error) => {
                        eprintln!("Error: {}: {error}", path.display());
                        failed = true;
                    }
                }
            }
        }
    }

    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn android_input(
    cli: &Cli,
    path: &Path,
    decompiler: &Decompiler,
    writer: &mut OutputWriter,
) -> Result<()> {
    use abyssflower_lib::{dex::resources::AndroidResources, DexRepository};
    let options = decompiler.options();
    if cli.resources {
        return AndroidResources::open(path, options)?.emit(|name, text| {
            if writer.directory.is_some() {
                let path = writer.write_relative(Path::new(name), text)?;
                eprintln!("Wrote {}", path.display());
            } else {
                println!("// {name}\n{text}");
            }
            Ok(())
        });
    }
    let repository = if let Some(data) = &cli.cdex_data {
        DexRepository::from_compact(path, data, options)?
    } else {
        DexRepository::open(path, options)?
    };
    if cli.list_classes {
        for name in repository.class_names() {
            println!("{}", name.replace('/', "."));
        }
        return Ok(());
    }
    if writer.directory.is_some() {
        return repository.decompile_into(options.language, cli.class.as_deref(), |output| {
            writer.emit(&output, None)
        });
    }
    let prefix = if cli.smali { "#" } else { "//" };
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    repository.decompile_into(options.language, cli.class.as_deref(), |output| {
        writeln!(stdout, "{prefix} {}", output.class_name)?;
        for diagnostic in &output.diagnostics {
            eprintln!("Warning: {}", diagnostic.message);
        }
        stdout.write_all(output.source.as_bytes())?;
        Ok(())
    })?;
    stdout.flush()?;
    Ok(())
}

struct OutputWriter {
    directory: Option<(PathBuf, cap_std::fs::Dir)>,
    created_directories: std::collections::HashSet<PathBuf>,
    written: std::collections::HashSet<String>,
}

impl OutputWriter {
    fn new(output_dir: Option<&Path>) -> Result<Self> {
        let directory = output_dir
            .map(|dir| -> Result<_> {
                std::fs::create_dir_all(dir)?;
                let root = std::fs::canonicalize(dir)?;
                let directory =
                    cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
                Ok((root, directory))
            })
            .transpose()?;
        Ok(Self {
            directory,
            created_directories: Default::default(),
            written: Default::default(),
        })
    }

    fn emit(&mut self, output: &DecompileOutput, origin: Option<&str>) -> Result<()> {
        for diagnostic in &output.diagnostics {
            eprintln!("Warning: {}", diagnostic.message);
        }
        if self.directory.is_some() {
            let path = self.write(output)?;
            eprintln!("Wrote {}", path.display());
        } else {
            if let Some(origin) = origin {
                println!("// Decompiled from: {origin}");
            }
            print!("{}", output.source);
        }
        Ok(())
    }

    fn write(&mut self, output: &DecompileOutput) -> Result<PathBuf> {
        let relative = output_path(Path::new(""), output)?;
        self.write_relative(&relative, &output.source)
    }

    // Case-distinct JVM names can resolve to the same file on Windows.
    // Keep the Java basename intact (public classes must match their file).
    fn unique_relative(&mut self, relative: &Path) -> PathBuf {
        let mut path = relative.to_owned();
        let mut n = 0;
        while !self.written.insert(path.to_string_lossy().to_lowercase()) {
            n += 1;
            path = PathBuf::from(format!("__collision_{n}")).join(relative);
        }
        path
    }
    fn write_relative(&mut self, relative: &Path, text: &str) -> Result<PathBuf> {
        let unique = self.unique_relative(relative);
        let relative = unique.as_path();
        let (root, directory) = self.directory.as_ref().unwrap();
        if let Some(parent) = relative.parent() {
            if !self.created_directories.contains(parent) {
                directory.create_dir_all(parent)?;
                self.created_directories.insert(parent.to_path_buf());
            }
        }
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        let mut file = directory.open_with(relative, &options)?;
        file.write_all(text.as_bytes())?;
        Ok(root.join(relative))
    }
}

#[cfg(test)]
fn write_output(dir: &Path, output: &DecompileOutput) -> Result<PathBuf> {
    OutputWriter::new(Some(dir))?.write(output)
}

fn output_path(dir: &Path, output: &DecompileOutput) -> Result<PathBuf> {
    abyssflower_lib::decompiler::validate_class_name(&output.class_name)?;
    let mut path = dir.to_path_buf();
    let mut parts = output.class_name.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() {
            path.push(part);
        } else {
            let extension = match output.language {
                DecompileLanguage::Kotlin => "kt",
                DecompileLanguage::Smali => "smali",
                _ => "java",
            };
            path.push(format!("{part}.{extension}"));
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(class_name: &str) -> DecompileOutput {
        DecompileOutput {
            source: String::new(),
            language: DecompileLanguage::Java,
            class_name: class_name.into(),
            diagnostics: vec![],
        }
    }

    #[test]
    fn case_distinct_classes_keep_both_contents_and_basenames() {
        let root = std::env::temp_dir().join(format!("abyssflower-case-{}", std::process::id()));
        let mut writer = OutputWriter::new(Some(&root)).unwrap();
        let mut upper = output("pkg/R");
        upper.source = "class R {}".into();
        let mut lower = output("pkg/r");
        lower.source = "class r {}".into();
        let first = writer.write(&upper).unwrap();
        let next = writer.write(&lower).unwrap();
        assert_eq!(std::fs::read_to_string(first).unwrap(), upper.source);
        assert_eq!(std::fs::read_to_string(&next).unwrap(), lower.source);
        assert!(next.ends_with("pkg/r.java"));
        drop(writer);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn output_path_stays_below_root() {
        let output = output("pkg/sub/Foo");
        assert_eq!(
            output_path(Path::new("out"), &output).unwrap(),
            Path::new("out/pkg/sub/Foo.java")
        );
    }

    #[test]
    fn writes_nested_output_below_capability_root() {
        let root = std::env::temp_dir().join(format!(
            "abyssflower-output-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = write_output(&root, &output("pkg/sub/Foo")).unwrap();
        assert!(target.starts_with(std::fs::canonicalize(&root).unwrap()));
        assert!(target.parent().unwrap().is_dir());
        assert_eq!(target.file_name().unwrap(), "Foo.java");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_output_through_link_outside_root() {
        let unique = format!(
            "abyssflower-output-link-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(format!("{unique}-root"));
        let outside = std::env::temp_dir().join(format!("{unique}-outside"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = root.join("pkg");

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_dir(&outside, &link) {
            if error.kind() == std::io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(1314)
            {
                std::fs::remove_dir_all(root).unwrap();
                std::fs::remove_dir_all(outside).unwrap();
                return;
            }
            panic!("could not create test directory link: {error}");
        }

        assert!(write_output(&root, &output("pkg/Escape")).is_err());
        assert!(!outside.join("Escape.java").exists());
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }
}
