# Usage

This page keeps the complete CLI, MCP, FFI, and build reference. The
[README](../README.md) is the short entry point.

Building requires a stable Rust toolchain with Cargo, and the commands below
assume you run them from the repository root. Normal decompilation does not
need a Java, Kotlin, or JVM runtime; only recompiling the Kotlin fixture corpus
does.

## CLI

```bash
abyssflower <class-file>
abyssflower file1.class file2.class ...
abyssflower <class-file> -o <output-dir>
abyssflower <classes-directory> -o <output-dir>
abyssflower --jar app.jar -o <output-dir>
abyssflower --jar app.jar --entry com/example/Main.class
```

Individual class files and single archive entries may be written to stdout.
Directory inputs and complete archives require `--output`; when `-o` is used,
sources are written below that directory and each path is printed on stderr.

Output language is selected with `--java`, `--kotlin`, or `--auto` (the
default). `--kotlin` fails when valid Kotlin metadata is absent. `--auto` falls
back to Java and reports a diagnostic when Kotlin metadata is malformed.

Exit status is `0` on success, `2` for invalid arguments or missing required
options, and `1` for decompilation, input/output, or other runtime failures.

Batch inputs are parsed in parallel. Related Kotlin classes share one indexed
group context, so nested classes, companions, and multifile facades can be
resolved consistently.

### Kotlin recovery details

When Kotlin metadata is present, declarations recover `data class` `val`/`var`
parameters with synthetic members filtered, `object` and `companion object`
forms, `sealed`/`enum` hierarchies, extension receivers, generic bounds and
`in`/`out` variance, nullable (`T?`) and function (`(T) -> R`) types, default
arguments from `$default` methods, property initializers, and `operator`,
`infix`, `inline`, `reified`, `suspend`, and `tailrec` modifiers. Expressions
recover safe calls, Elvis chains, string templates, destructuring, ranges, and
iterator-based `for` loops. Java output covers classes without usable metadata.

### Resource limits

Inputs are resource-bounded by default:

| Limit | Default | Option |
| --- | ---: | --- |
| Class file | 64 MiB | `--max-class-size` |
| Archive file | 512 MiB | `--max-archive-size` |
| Uncompressed archive entry | 64 MiB | `--max-archive-entry-size` |

The values are byte counts and may be reduced or raised. Source files written
with `-o` are derived from validated JVM class names and remain below the output
directory. Class names that would escape that directory are rejected.

### Library bulk APIs

`Decompiler::decompile_paths_into` and `Decompiler::decompile_jar_into` deliver
owned `DecompileOutput` values to a fallible callback instead of retaining every
result. The collecting methods remain available and sort their complete results
by class name. See [Performance and memory](PERFORMANCE.md) for batching and
memory behavior.

## Android

See [Android bytecode and resources](ANDROID.md) for DEX (including 041), CompactDEX 001,
MultiDex APK, Smali, binary XML and the Rust analysis API. For split CompactDEX
input, use `abyssflower classes.cdex --cdex-data shared.bin`.

## MCP server

Run as an [MCP](https://modelcontextprotocol.io) server over stdio to expose
decompilation tools to AI assistants:

```bash
abyssflower --mcp
```

MCP support is enabled by the default `mcp` feature. A binary built with
`--no-default-features` reports that MCP support is unavailable.

Claude Desktop configuration (`claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "abyssflower": {
      "command": "/path/to/abyssflower",
      "args": ["--mcp"]
    }
  }
}
```

Exposed tools:

| Tool | Parameters | Description |
| --- | --- | --- |
| `decompile_file` | `path` | Decompile a `.class` file at the given path |
| `decompile_jar_entry` | `jar_path`, `class_path` | Decompile one class entry from a JAR |
| `decompile_android_class` | `path`, `class_name`, optional `smali` | Decompile a named class in a DEX, CompactDEX or APK |
| `decompile_bytes` | `bytes_base64` | Decompile base64-encoded `.class` bytes |

## Shared library (DLL / SO / dylib)

`cargo build --release` produces a shared library alongside the CLI:

| Platform | File |
| --- | --- |
| Windows | `abyssflower_lib.dll` |
| Linux | `libabyssflower_lib.so` |
| macOS | `libabyssflower_lib.dylib` |

### C API

```c
// Decompile from raw bytes (auto-detects Kotlin/Java)
char* abyssflower_decompile(const uint8_t* data, size_t len);

// Decompile forcing Java output
char* abyssflower_decompile_java(const uint8_t* data, size_t len);

// Decompile a .class file by path
char* abyssflower_decompile_file(const char* path);

// Decompile a class entry from a JAR file
char* abyssflower_decompile_jar_entry(const char* jar_path, const char* class_path);

// Read one DEX, CompactDEX or APK class. Use 0 for automatic source selection or 1 for Smali.
char* abyssflower_decompile_android_class(const char* path, const char* class_name, uint8_t smali);

// Free a returned string (must call after using the result)
void abyssflower_free(char* ptr);

// Get the crate version (static, do NOT free)
const char* abyssflower_version();
```

The decompilation functions return `NULL` on error. `abyssflower_free` accepts
`NULL`. The version string comes from the crate metadata and reports `0.4.0`.

### Python example

Run this from the repository root after `cargo build --release`:

```python
import ctypes
import sys
from pathlib import Path

library_names = {
    "win32": "abyssflower_lib.dll",
    "linux": "libabyssflower_lib.so",
    "darwin": "libabyssflower_lib.dylib",
}
lib = ctypes.CDLL(str((Path("target/release") / library_names[sys.platform]).resolve()))

lib.abyssflower_decompile_file.restype = ctypes.c_void_p
lib.abyssflower_decompile_file.argtypes = [ctypes.c_char_p]
lib.abyssflower_decompile_jar_entry.restype = ctypes.c_void_p
lib.abyssflower_decompile_jar_entry.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
lib.abyssflower_free.restype = None
lib.abyssflower_free.argtypes = [ctypes.c_void_p]


def print_source(ptr):
    if not ptr:
        raise RuntimeError("decompilation failed (NULL returned)")
    try:
        print(ctypes.string_at(ptr).decode("utf-8"))
    finally:
        lib.abyssflower_free(ptr)


# Decompile a checked-in class file
print_source(lib.abyssflower_decompile_file(b"tests/kotlin_classes/data_class/A.class"))

# Placeholder paths: replace with your own JAR and its internal entry.
# This JAR is not in the repository, so the call returns NULL and this demo
# reports it instead of printing.
try:
    print_source(lib.abyssflower_decompile_jar_entry(b"app.jar", b"com/example/Main.class"))
except RuntimeError as error:
    print(f"skipped placeholder JAR: {error}")
```

### C example

```c
#include <stdio.h>
#include <stdint.h>

extern char* abyssflower_decompile_file(const char* path);
extern void abyssflower_free(char* ptr);

int main(void) {
    char* result = abyssflower_decompile_file("tests/kotlin_classes/data_class/A.class");
    if (result) {
        printf("%s\n", result);
        abyssflower_free(result);
    }
    return 0;
}
```

## Build and test

```bash
cargo build --release
cargo test
cargo test --no-default-features
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
```

The binary is at `target/release/abyssflower` (`.exe` on Windows).

Kotlin integration and CLI fixtures are unmodified files from JetBrains' official
Kotlin compiler TestData, pinned to v2.2.0. Sources and compiled classes are
checked in, so tests run offline without a Kotlin compiler. See
[fixture provenance and regeneration instructions](../tests/kotlin_data/README.md),
including HTTP proxy configuration and the measured comparison.

## How it works

1. **Class file parsing** reads the constant pool, fields, methods, attributes,
   and the Kotlin metadata annotation.
2. **Kotlin metadata decoding** deserializes the protobuf-encoded `@Metadata`
   annotation to recover types, generics, modifiers, and class structure.
3. **CFG construction** builds a control flow graph from bytecode instructions.
4. **Structural recovery** turns the CFG into a statement tree (`if`/`else`,
   loops, `switch`/`when`, `try`/`catch`) using dominator-based analysis.
5. **Stack simulation** recovers expressions from the JVM operand stack.
6. **Kotlin rendering** applies pattern detection for safe calls, Elvis
   expressions, string templates, destructuring, ranges, and related idioms.

Steps 1–2 parse the input; 3–5 recover structure and expressions; 6 renders the
result. Review recovered code before relying on it, especially for obfuscated or
heavily optimized inputs.
