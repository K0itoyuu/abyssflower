# Android bytecode and resources

Build with Rust 1.98 or newer. The native CLI and library run without a JDK,
Android SDK or external decompiler. The commands below use the checked-in test
APK and DEX files. Run them from the repository root after `cargo build`.

```sh
target/debug/abyssflower tests/android/multi.apk --list-classes
target/debug/abyssflower tests/android/multi.apk --class fixture.AndroidFlow
target/debug/abyssflower tests/android/multi.apk --class A --kotlin
target/debug/abyssflower tests/android/flow.dex --smali -o artifacts/smali
target/debug/abyssflower tests/android/multi.apk -o artifacts/sources
target/debug/abyssflower tests/android/multi.apk --resources -o artifacts/resources
```

Pass one `.dex`, `.cdex` or `.apk` as the positional argument. With no output directory,
the CLI prints the selected units to stdout. Class selection accepts `pkg.Name`,
`pkg/Name` or `Lpkg/Name;`. Quote descriptors and `$` in nested class names when
using a shell. The list is sorted and includes synthetic classes. A selected
nested Kotlin class can be emitted with its enclosing declaration.

| Mode | Output |
| --- | --- |
| `--auto` (default) | Kotlin when metadata and lowering succeed, otherwise Java. Recovery failures carry diagnostics. |
| `--java` | Java for every selected definition, including Kotlin file facades. |
| `--kotlin` | Kotlin source units. Select a Kotlin class in a mixed APK. Missing or undecodable metadata on a standalone declaration is an error. |
| `--smali` | One `.smali` file per selected DEX definition, including handlers, annotations and available debug information. |
| `--resources` | Decoded `AndroidManifest.xml`, `res/**/*.xml` and XML paths referenced by the resource table, plus `resources.tsv` with IDs, symbolic names, configurations and values from `resources.arsc`. |

`--resources` can also read a resources-only APK. The resource table resolves
application references in XML, including paths under renamed directories such
as `r/`. Invalid attribute names are represented by `attr_0x` plus the resource
ID. When output paths differ only in case, the CLI writes subsequent files
under `__collision_1/`, `__collision_2/` and so on to preserve both basenames.
The exported files serve inspection. An Android
SDK project, signatures, native libraries and asset extraction are outside the
scope of this mode.

## Large APKs

Use the default mode for throughput. It retains the indexed DEX images in
memory, builds Kotlin classes in parallel, and batches Java output in input
order. Set `RAYON_NUM_THREADS` before starting the CLI to limit worker count.

```sh
abyssflower app.apk --auto --low-memory > sources.txt
```

`--low-memory` creates a private temporary file for each expanded APK DEX
entry. Provision temporary storage for all DEX images, including any expanded
CompactDEX data. Logical DEX 041 headers share a single image. The reader maps
pages on demand, releases each working view when done and closes the temporary
files when the repository is dropped, including on early return. In large
multidex batches it can also rebuild Kotlin fallback graphs on demand. The
memory and time tradeoff depends on the input, filesystem and OS page cache.

For Rust, set `DecompileOptions { low_memory: true, ..Default::default() }`
and consume `Decompiler::decompile_apk_into` output as it arrives. Collecting
all units with `decompile_apk` keeps the complete source text in memory.
`DexRepository::from_apk` and `DexRepository::open` accept the same options.

## DEX 041 and CompactDEX

A DEX 041 container can have multiple logical headers. The CLI processes all
of them in order, including inside an APK's `classes*.dex` entries. Offsets
are absolute within the container. Logical files can share strings and other
sections while keeping independent class and member IDs.

```sh
abyssflower tests/android/container.dex --list-classes
abyssflower tests/android/container.dex --class fixture.AndroidFlow --java
abyssflower tests/android/container.dex --class A --kotlin
abyssflower tests/android/flow.cdex --smali
abyssflower tests/android/data.cdex -o artifacts/compact
```

CompactDEX 001 stores fixed tables in the main section. For a self-contained
file the reader locates the data area using `data_off`. When the two sections
are separate, pass the **entire shared data area** starting at ART's `DataBegin`,
including any bytes before `owned_data_begin`. The two input sizes together
count against `--max-class-size`.

```sh
abyssflower classes.cdex --cdex-data shared.bin --list-classes
abyssflower classes.cdex --cdex-data shared.bin --class com.example.Main -o out
```

`DexRepository::parse(bytes)` indexes all logical files. `DexFile::parse_all`
returns them individually. `DexFile::parse` accepts exactly one logical file
and rejects a multi-header container to avoid losing classes. Use
`DexFile::parse_compact(main, shared_data)` for separate byte slices or
`DexRepository::from_compact(main_path, data_path, options)` for paths.
`DexFile::format()` identifies the source format. For CompactDEX, `header()`,
`view()` and member offsets describe an internal DEX 039 image. Its code
headers, try alignment, debug offsets and data references have been expanded
for the existing analysis and Smali readers. The original files are read-only.

## Rust API

```rust
use abyssflower_lib::{Decompiler, DexRepository, Result};

fn example() -> Result<()> {
    let decompiler = Decompiler::default();
    let path = "tests/android/multi.apk";
    let repo = DexRepository::open(path, decompiler.options())?;
    for name in repo.class_names() {
        println!("{name}");
    }
    if let Some(loc) = repo.find("fixture.AndroidFlow") {
        let file = &repo.files()[loc.dex_id];
        let analysis = file.analyze()?;
        let members = file.members(loc.class_index)?;
        for m in members.methods().filter(|m| m.code_off != 0) {
            let method = analysis.method_ir(m)?;
            println!("{} blocks", method.blocks.len());
        }
    }
    repo.decompile_into(decompiler.options().language, None, |unit| {
        println!("{}", unit.class_name);
        Ok(())
    })
}
```

`DexFile::parse` accepts a vector or byte slice. `view()` exposes the lazy string,
type, prototype, member, annotation and call-site tables from `asc-dex`. Use
`file.code(method.code_off)`, `dex::instructions(&code)` and `file.debug_info(&code)`
for instruction-level access. `Instruction.pc` and `target()` use byte offsets.
DEX exception and debug addresses use 16-bit code units.

`Decompiler::decompile_dex_into` accepts bytes and `decompile_apk_into` accepts a
path. Returning an error from the callback stops emission. The collecting
versions `decompile_dex` and `decompile_apk` sort by binary class name.
`decompile_android_class(path, name)` selects one unit. See [Usage](USAGE.md)
for the corresponding C ABI and MCP tools. `dex::resources::AndroidResources`
provides `manifest()`, `xml(path)` and an optional `ResTable` for programmatic
resource lookup, including configuration-specific values.

## Implementation and limits

* The reader accepts little-endian DEX 035, 037, 038, 039, 040, 041 and
  CompactDEX 001. VDEX extraction and restoration of quickened instructions
  are outside this reader. Header and range validation does not authenticate
  the archive.
* APK input uses the root `classes.dex`, `classes2.dex`, `classes3.dex` and so on,
  in numeric order. Duplicate class definitions are an error. The repository
  indexes binary names and resolves methods by owner, name and descriptor.
* Standalone DEX uses `--max-class-size`. APK reads apply `--max-archive-entry-size`
  per expanded entry and `--max-archive-size` to both the input file and total
  expanded bytes read per operation. All DEX bytes stay available for lookup.
  Source mode builds one semantic DEX model at a time. It caches external
  Kotlin signatures per run with limits on both classes and members, batches
  Java output and groups Kotlin declarations by owner. Large multidex inputs merge rendered
  fragments after the last DEX for each group. Hosts and companion objects
  are rendered together to resolve property initializers. Multifile parts are
  merged at the end. The input limits do not bound total process memory.
* `asc-dalvik` and `asc-smali` decode instructions and disassemble classes.
  `droidsaw-dex` builds the register CFG, SSA and inferred types. Unsupported
  DEX instructions can trigger its Java fallback, reported in diagnostics.
* `ir::MethodIr::from_jvm` and `DexAnalysis::method_ir` build the same graph.
  Each `IrBlock` contains ordered assignments, effects and catch bindings,
  followed by an `Exit` with explicit operands and successor IDs. Handler
  ranges use block IDs. The stack frontend materializes values shared across
  edges. The register frontend coalesces phi inputs into mutable locals,
  tracks uninitialized references moved into constructor ranges, and uses
  reaching definitions for arguments beyond the first five register words.
  If a protected allocation terminates in a throw before initialization,
  the handler sees the previous register value. The writer annotates the
  allocation because no constructor invocation exists in the input.
  `MethodIr::structured()` recovers loops, branches and exception regions.
  When a monitor cleanup only releases a lock and rethrows the exception,
  the enclosing handler also applies to the synchronized body.
  Java and Kotlin share the structured writer in `src/codegen/method_ir.rs`.
  When expanding a shared branch would duplicate the same code many times,
  the writer can use an explicit block number and a dispatch loop.
  Existing matchers handle JVM expression joins and advanced Kotlin idioms.
  When the stack view loses an operand at a join, the Kotlin renderer can
  use the original DEX register graph to recover it.
  For these Kotlin matchers and `DexAnalysis::lower_class`, `src/dex/compat.rs`
  schedules a decoded instruction view from the graph. Direct Java rendering
  of DEX classes uses the graph without scheduling this view.
* Kotlin uses the project's metadata reader. The DEX adapter separates register
  lifetimes with SSA, joins phi inputs, eliminates spills, and recovers compiler
  patterns including null checks, enum mappings, a suspend Unit tail and
  zero-capture D8 `Function0` wrappers. Captured or merged synthetic classes,
  complex state machines, unsupported custom bootstraps and code heavily
  rewritten by R8 may require Java or Smali inspection. Original identifiers
  and metadata stripped by optimization cannot generally be reconstructed.
  When a default argument stub and its Kotlin metadata disagree about the
  argument layout, the original call is retained. Check diagnostics for
  unresolved initializers, lock regions and fallback calls.
* `asc-axml` and `asc-arsc` decode Android resources. See the
  [third-party notices](../THIRD_PARTY_NOTICES.txt) for library attribution.

## Reproduction

`cargo test --locked --test android_integration` uses the checked-in files in
`tests/android`. `multi.apk` combines independently compiled fixtures including
an `A` and `A$Companion` split between two DEX files. The Kotlin fixtures reuse
entry point names, so each corpus case is recompiled separately. The
`range.dex` fixture exercises a constructor with six arguments. The comparison
script recompiles the result and compares 41 inputs against the Java original.
`branches.dex` checks 380 results for comparisons, side effects, shared
boolean exits and loops with a switch at the header. The 24 cases in
`locks.dex` check normal returns, early returns and exception handlers
using `Thread.holdsLock` inside and outside the critical section.
`priority.dex` distinguishes Kotlin enum arguments from the hidden name
and ordinal. Pass `--kotlinc path/to/kotlinc` to the regeneration and
comparison scripts to rebuild and exercise this fixture.

D8 8.9.35 generates `container.dex` with two headers and one shared string
pool. `compact_fixture.py` converts D8 output into three CompactDEX 001
fixtures. The tests compare their Smali and source against the standard DEX
files. They also exercise detached data, compact preheaders, malformed inputs
and a mixed APK. The compact fixtures were checked independently with dexlib2
2.5.2 using class annotations, register counts, instruction lengths, try blocks
and debug records.

```sh
# Rebuild the small fixtures with R8 8.9.35 (includes D8) and AAPT2 8.9.1.
python tests/android/regenerate.py --r8 path/to/r8.jar --aapt2 path/to/aapt2
# Recompile Java and compare JVM, D8 and R8 results. Optionally pass --kotlinc path/to/kotlinc.
python tests/android/compare.py target/debug/abyssflower
# Compare the official Kotlin cases with the local Kotlin compiler distribution.
python tests/kotlin_data/compare.py --d8 path/to/r8.jar --output artifacts/android-audit
```

See [Kotlin fixture provenance](../tests/kotlin_data/README.md) for the pinned
Kotlin compiler and the additional `--variants` option. To use a local compiler
installation outside the repository, supply `--compiler-classpath` with the Kotlin
compiler and its dependencies and `--stdlib` with the standard library JAR. The Android comparison
uses D8 with minimum API 28. Each original JVM fixture and its recovered source
run in independent class loaders.

## Measured corpus results

On Windows x86_64 with JDK 25, D8 8.9.35 converted the 29 groups of checked-in
Kotlin 2.2.0 classes to DEX separately. Kotlin 2.3.21 recompiled the recovered
sources targeting Java 8. The `--d8 --variants` comparison produced these results.

| Check | Matched |
| --- | ---: |
| Decompiled and recompiled | 29 / 29 |
| Original `box()` results | 29 / 29 |
| Separately compiled client probes | 6 / 6 |
| Loop and evaluation variants | 7 / 7 |

All 29 cases differed from the original at the token level. The runtime checks
cover these specific inputs. `tests/android/compare.py` also compared the
recompiled Java output against `AndroidFlow.java`, matching 280 results each
for JVM, D8, R8, DEX 041 and CompactDEX. The `invoke-custom` lambda also matched
on both standard and compact input. The Kotlin data class from both the 041
container and CompactDEX recompiled and returned `OK` from `box()`.
