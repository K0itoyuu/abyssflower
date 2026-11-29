# Official Kotlin compiler fixtures

All Kotlin source fixtures are unmodified files from JetBrains'
[Kotlin compiler TestData](https://github.com/JetBrains/kotlin/tree/631e9fdbe59cc92ac1e88e6ff3bbf4418b3ab9da/compiler/testData),
pinned to **v2.2.0**, commit `631e9fdbe59cc92ac1e88e6ff3bbf4418b3ab9da`.
`manifest.json` maps each fixture name to its original path relative to
`compiler/testData/`; the same directory structure is retained here.

This is a selection of 29 official JVM-compatible codegen cases covering data
classes, mutable properties, generics and variance, objects and companions,
sealed classes, enums and `when`, extensions, suspend functions and interfaces,
inline/reified functions, default arguments and constructors, function types,
destructuring, range and iterator loops, custom getters, string templates,
nullable types, safe calls, and operators. It replaces the previous hand-written
Kotlin fixtures; it does not vendor the entire upstream compiler test suite.

The upstream [Apache 2.0 license](LICENSE.txt), [copyright](COPYRIGHT.txt), and
[notice](NOTICE.txt) are included. `sources.sha256` records the original source
and license file hashes. Do not edit the vendored Kotlin sources locally.

Each case is compiled independently with the official Kotlin **2.2.0** compiler
and `-Xjdk-release=8`, since upstream cases reuse names such as `A` and `box()`.
Only the resulting `.class` files are checked in under
`../kotlin_classes/<fixture>/`, with hashes in `classes.sha256`.
Rust integration and CLI tests use these files directly, so `cargo test` needs
neither Kotlin nor Java nor network access. These are decompiler assertions;
they do not run the upstream compiler test harness or its `box()` entry points.

See [the measured comparison](COMPARISON.md) for compilation and behavior results.
Rust regressions cover anonymous objects, erased collection types, delayed inline
variable scopes, single evaluation of nullable loop inputs, and non-local returns.
The comparison tool additionally checks recompilation and runtime behavior.

Run the corpus comparison with the cached compiler and a newly built executable:

```sh
cargo build
python tests/kotlin_data/compare.py --output artifacts/kotlin-audit/current --variants
```

The output directory must be new. It contains the executable snapshot, generated
sources, source diffs, compiler/runtime logs, and `report.json` / `report.md`.
Use `--baseline path/to/earlier/report.json` to include earlier counts. Original
and recompiled classes execute in separate JVM class loaders. Six additional
client probes exercise reified types, omitted named arguments, nullable inputs,
both enum branches, invocation of a returned lambda, iterator creation counts,
and non-local returns through inline functions. No downloads are made.

`--variants` also checks seven temporary source variations: null, empty, wrong,
and stateful loop inputs, plus zero-iteration and later non-local return paths.
Each variation is compiled, decompiled, recompiled, and compared independently;
the vendored official sources stay unchanged. Use `--fixtures range_loop
iterator_loop` to select cases during development.

Verify the checked-in corpus without downloading or compiling anything:

```sh
python tests/kotlin_data/regenerate.py --verify
```

To download the original sources again and rebuild all classes, install Python
3.9+, `curl`, and a JDK 17 or newer, then run from the repository root:

```sh
python tests/kotlin_data/regenerate.py --download --proxy http://localhost:7897
```

Every download, including the compiler distribution when needed, uses the HTTP
proxy (default `http://localhost:7897`) and is checked against its pinned SHA-256.
The compiler is cached in the ignored `kotlinc/` and `kotlin-compiler.zip` paths.
To rebuild from the vendored sources, omit `--download`. To check that a rebuild
reproduces the checked-in classes byte for byte without replacing them, use:

```sh
python tests/kotlin_data/regenerate.py --check
```

For a corpus update, select self-contained JVM-compatible official cases, update
the pinned revision, manifest and source hashes together, regenerate the classes,
and update the corresponding assertions in `../kotlin_integration.rs`.
