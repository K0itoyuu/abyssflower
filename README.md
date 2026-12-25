# Abyssflower

A Kotlin-first JVM and Android bytecode decompiler written in Rust.

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

Abyssflower turns `.class` files back into readable Kotlin, using the Kotlin
`@Metadata` annotation to restore constructs that the bytecode erases: data
classes, companions, extension receivers, nullability, and expression idioms.
Java output is available for classes without usable Kotlin metadata.

The current source tree also reads DEX (including 041 containers), CompactDEX
001 and MultiDex APK files. See the
[Android guide](docs/ANDROID.md) for Smali, source and resource extraction.

## 0.5.0

This release adds Android DEX, CompactDEX, and APK decompilation (including
Smali and resource extraction), improves Java and Kotlin recovery, and adds
a low-memory mode for large APKs.

Download a native executable from [the 0.5.0 release](https://github.com/K0itoyuu/abyssflower/releases/tag/v0.5.0):

| Platform | x86_64 | ARM64 |
| --- | --- | --- |
| Linux | [Download](https://github.com/K0itoyuu/abyssflower/releases/download/v0.5.0/abyssflower-linux-x86_64) | [Download](https://github.com/K0itoyuu/abyssflower/releases/download/v0.5.0/abyssflower-linux-aarch64) |
| macOS | [Download](https://github.com/K0itoyuu/abyssflower/releases/download/v0.5.0/abyssflower-macos-x86_64) | [Download](https://github.com/K0itoyuu/abyssflower/releases/download/v0.5.0/abyssflower-macos-aarch64) |
| Windows | [Download](https://github.com/K0itoyuu/abyssflower/releases/download/v0.5.0/abyssflower-windows-x86_64.exe) | [Download](https://github.com/K0itoyuu/abyssflower/releases/download/v0.5.0/abyssflower-windows-aarch64.exe) |

The release also includes shared libraries and a
[SHA256SUMS](https://github.com/K0itoyuu/abyssflower/releases/download/v0.5.0/SHA256SUMS)
file. On Linux and macOS, run `chmod +x` on the downloaded executable.

## Quick start

To build from source, use Rust 1.98 or newer with Cargo ([rustup](https://rustup.rs/))
and run the commands below from the repository root. Decompiling `.class` files needs
no Java, Kotlin, or JVM runtime. Recompiling the Kotlin fixtures for the
comparison suite is separate and does need a JDK and compiler.

```bash
# Build and decompile one checked-in Kotlin fixture to stdout
cargo run --release --quiet -- \
  tests/kotlin_classes/safe_call/SafeCallWithElvisFoldingKt.class
```

```kotlin
// Decompiled from: tests/kotlin_classes/safe_call/SafeCallWithElvisFoldingKt.class
fun String.foo(): String? {
        return null
}
fun test(a: String?, b: String?, c: String): String {
        return a ?: (b?.foo()) ?: c
}
fun box(): String {
        return test(null, "abc", "OK")
}
```

This is the actual, unedited output from the command above, with body
indentation preserved as emitted. Use `-o <dir>` for directories and complete
archives, or `--jar app.jar` for a whole JAR. The same build also exposes an MCP
server (`--mcp`) and a shared library with a C ABI; see [Usage](docs/USAGE.md)
for the full flag and interface reference.

## What it does

- **Recovers Kotlin declarations.** Data classes with `val`/`var` parameters,
  objects and companions, sealed hierarchies, enums, generic bounds and
  variance, nullable and function types, extension receivers, default
  arguments, property initializers, and operator/infix/tailrec modifiers.
- **Recovers Kotlin expressions.** Safe calls, Elvis chains, string templates,
  destructuring declarations, ranges, and iterator-based `for` loops, rather
  than leaving their lowered bytecode patterns in the source.
- **Runs on real inputs, and embeds.** Single files, directories, and JARs with
  bounded-parallel parsing and input limits; the same build also serves an MCP
  server and a C ABI shared library. Java output handles classes without
  metadata.

## Correctness evidence

The Kotlin fixtures are unmodified files from JetBrains' official Kotlin
compiler TestData, pinned to Kotlin 2.2.0. In the measured comparison on
Windows, with recompiled output isolated from the originals:

| Check | Result |
| --- | ---: |
| Fixtures decompiled | 29 / 29 |
| Recompiled successfully | 29 / 29 |
| Original `box()` results matched | 29 / 29 |
| Additional client probes matched | 6 / 6 |
| Input variants matched | 7 / 7 |

Every original `box()` returned `OK`. These results cover this included corpus,
not arbitrary inputs. See [the measured comparison](tests/kotlin_data/COMPARISON.md)
and [fixture provenance](tests/kotlin_data/README.md).

## Performance

For large APKs, use [`--low-memory`](docs/ANDROID.md#large-apks) to back DEX
images with temporary files and release Kotlin fallback graphs earlier.
The default mode keeps DEX images in memory for faster access.

The release tag `v0.3.1` (commit `2dcc6c9907d5704669786dacebc8535a272132a7`)
was built and compared with a 0.4.0 development snapshot on Windows 10 x86_64,
using rustc 1.99.0, release `--no-default-features`, an identical `Cargo.lock`,
and four Rayon workers. Both binaries decompiled the same 2,048-class synthetic
Java archive through the full CLI. Five measured runs per binary followed one
excluded warmup, alternating between the two builds.

| Measurement | v0.3.1 tag | 0.4.0 development |
| --- | ---: | ---: |
| Median elapsed time, full CLI | 1.875 s | 1.474 s (21.4% less) |
| Sampled peak working set | 39.47 MiB | 6.78 MiB (82.8% less) |
| Emitted source files with matching SHA-256 | 2,048 | 2,048 |

Elapsed time includes process startup, archive decompression, rendering, and
source writes. Peak working set is the native process peak sampled every 5 ms.
Every one of the 2,048 output files matched between versions across all twelve
runs. These are workload-specific results, not a universal speedup guarantee,
and the working-set figure is neither a heap measurement nor an allocation
count.

Method, limits, and per-run data are in
[Performance and memory](docs/PERFORMANCE.md#031-to-040-development), with the
[raw benchmark report](docs/benchmarks/v0.3.1-v0.4.0.json) checked in alongside
it. Earlier workspace-only measurements there are distinct from this release-tag
comparison.

## Limitations

- Java decompilation is supported, but Kotlin reconstruction is the focus.
- Kotlin output may differ in token form while still recompiling: explicit
  types, equivalent expression shapes, declaration order, and split source
  files are expected differences.
- Metadata is required to recover Kotlin constructs; `--kotlin` therefore fails
  on classes without valid Kotlin metadata.
- Suspended-code and heavily inlined bodies may come back structurally correct
  but less idiomatic than their source.

## Documentation

- [Usage](docs/USAGE.md) — full CLI, MCP server, C/Python FFI, build and test.
- [Performance and memory](docs/PERFORMANCE.md) — workloads and bulk-output APIs.
- [v0.3.1 vs 0.4.0 benchmark report](docs/benchmarks/v0.3.1-v0.4.0.json) — raw samples and hashes.
- [Kotlin fixture comparison](tests/kotlin_data/COMPARISON.md) — measured results.
- [Fixture provenance](tests/kotlin_data/README.md) — pinned sources and rebuilds.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).

## Acknowledgments

- [Vineflower](https://github.com/Vineflower/vineflower) — a benchmark target for
  Java/Kotlin decompilation quality.
- [Fernflower](https://github.com/fesh0r/fernflower) — the analytical decompiler
  Vineflower builds on.
- [JetBrains](https://www.jetbrains.com/) — the Kotlin language and its metadata
  format.
