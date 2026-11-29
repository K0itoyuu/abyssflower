# Performance and memory

The performance work preserves the official Kotlin fixtures and their pinned
compiler. Correctness is checked independently through Rust regressions and the
decompile/recompile/runtime comparison in `tests/kotlin_data/compare.py`.

## 0.3.1 to 0.4.0 development

This comparison builds the exact [`v0.3.1` tag](https://github.com/K0itoyuu/abyssflower/tree/v0.3.1),
commit `2dcc6c9907d5704669786dacebc8535a272132a7`, and compares it with the
development snapshot used to prepare 0.4.0. At measurement time, the candidate's
package manifest and embedded executable version still reported 0.3.1. The
recorded binary and source hashes identify that snapshot, before the release
version update.

| Complete CLI workload | v0.3.1 | 0.4.0 development | Reduction |
| --- | ---: | ---: | ---: |
| Elapsed time | 1.875 s | 1.474 s | 21.4% |
| Sampled peak process working set | 39.47 MiB | 6.78 MiB | 82.8% |
| Source files with identical SHA-256 | 2,048 | 2,048 | All match |

Measured on Windows 10 x86-64 on 2026-11-29, with Rust 1.99.0, identical
`Cargo.lock` dependencies, the same release optimization settings, default
features disabled, and four Rayon workers. The input is a DEFLATE-compressed
JAR containing 2,048 distinct class names generated from the 1,143-byte
`ControlFlowFixture.class` fixture. Timing includes process startup,
decompression, decompilation, and writing source files to disk. Each revision
gets one excluded warmup and five alternating measured runs; the table reports
medians. Every emitted source hash matches in all 12 runs, including warmups.

Windows `GetProcessMemoryInfo` supplies the process peak working set, sampled
every 5 ms. This is a process-memory measurement, distinct from the instrumented
Rust heap measurements below. Results describe this synthetic small-class
archive on this machine; other class shapes, Kotlin-heavy projects, and storage
devices can have different results.

[Raw samples, build settings, and source/binary hashes](benchmarks/v0.3.1-v0.4.0.json)
are checked in with the documentation. Reproduce with two release binaries:

```sh
python tools/benchmark.py --output artifacts/performance/version-comparison \
  --before path/to/v0.3.1/abyssflower --after path/to/0.4.0-dev/abyssflower \
  --classes 2048 --repeats 5
```

## Workspace optimization measurements

Measured on Windows on 2026-11-29, using the same release profile and Rust
toolchain, with default features disabled and four Rayon workers. The baseline
is the workspace immediately before the performance changes, including the
preceding Kotlin correctness fixes. Exact source and executable hashes are
recorded in `artifacts/performance/provenance.json` and the CLI report.
These measurements isolate the optimization work; their baseline is not the
published `v0.3.1` tag.

For the complete CLI run over 2,048 classes, five alternating runs after one
warmup per binary gave these medians:

| Measurement | Before | After | Change |
| --- | ---: | ---: | ---: |
| Elapsed time, including source files written to disk | 1.767 s | 1.383 s | 21.7% less |
| Sampled peak process working set | 39.98 MiB | 6.66 MiB | 83.3% less |
| Emitted source files with identical SHA-256 | 2,048 | 2,048 | All match |

The instrumented Rust workloads report:

| Workload | Time before → after | Additional live heap before → after | Allocations before → after |
| --- | ---: | ---: | ---: |
| Kotlin classes rendered individually | 15.531 → 5.746 ms | 404,918 → 228,437 B | 146,481 → 55,311 |
| CFG and dominators, 256 diamonds | 1.320 → 0.475 ms | 314,528 → 243,808 B | 5,459 → 2,623 |
| 2,000 instructions, 96 scopes | 29.045 → 0.028 ms | 13,304 → 14,048 B | 194,006 → 103 |
| Kotlin expression, nine shared diamonds | 1.619 → 0.067 ms | 553,045 → 40,942 B | 9,382 → 414 |
| Kotlin directory, including file I/O | 17.476 → 12.681 ms | 1,540,270 → 1,210,177 B | 165,592 → 67,938 |
| 2,048-class archive, collecting library API | 210.937 → 216.099 ms | 29,248,288 → 2,995,016 B | 2,419,469 → 2,137,118 |

The collecting archive API trades 2.4% more time in this measurement for 89.8%
less additional live heap. The scope boundary list costs 744 additional live
bytes in its pressure workload while eliminating 99.95% of allocations. The
synthetic shared-diamond method simplifies to a single return; separate
regressions exercise 24 nontrivial value joins and retain throwing conditions.
These workload-specific results are not universal speedup guarantees.

The final Kotlin comparison still recompiles all 29 cases and matches all 29
`box()` results, six client probes, and seven input variants. Both Rust feature
configurations, formatting, and Clippy passed. That validation excluded the
Windows symlink test because the environment lacked directory-symlink
privileges. The release test now handles Windows error 1314 as an unsupported
environment and runs the assertion when symlink creation is available.
Vineflower-dependent tests retain their existing ignored status.

Local reports are under `artifacts/performance/` (including
`cli/report.json`, `cli/source-hashes.json`, and `summary.json`) and
`artifacts/kotlin-audit/performance-verified/`.
The baseline source snapshot is compressed in
`artifacts/performance/baseline-source.tar.gz`. Repeated CLI output directories
and intermediate build caches can be regenerated from the retained input archive
and benchmark tools.

## Execution and ownership

* CFG block IDs index their storage directly. Forward and reverse traversals use
  explicit work stacks, including exception edges, and do not use native DFS
  recursion.
* `InstructionSlice` shares one method's decoded instructions between the class,
  CFG, statement arena, and render context. Mutating a normalized coroutine copy
  uses copy-on-write, leaving the input class and existing views unchanged.
* Local debug names change at scope boundaries. Simulation processes a sorted
  boundary list instead of rebuilding a slot set and scanning every binding for
  every instruction. Nested ranges and gaps preserve their previous semantics.
* Dataflow inputs are indexed by their target block. Successors share an immutable
  outgoing state, contributions are borrowed during merges, and each work item
  appears in the queue at most once. State comparison is structural; floating
  constants compare JVM bits so NaN is reflexive and signed zero remains distinct.
* Expression recovery joins branch stacks before visiting their common suffix.
  A region requiring multiple independent phi values falls back to structured
  recovery, preserving single evaluation of the branch condition.
* Expression-only Kotlin methods avoid lexical binding analysis. Structured
  methods reuse one dominator tree. Dataflow runs a second time only when
  duplicated nullable values may need temporary bindings.
* Kotlin metadata is parsed once per input group. Lambda bootstraps and property
  initializers are cached at class scope; initializer simulations are released
  after extracting their source values. Constant-pool text, string constants,
  and lambda bodies share immutable string storage.
* Recursive arithmetic, casts, member access, assignments, and related source
  expressions append to a common output buffer. Specialized Kotlin call and
  bootstrap recovery retains its dedicated rendering rules. Loop substitution
  avoids copying expression trees when there are no completed value loops.

The release profile already enables optimization level 3, Thin LTO, and one
codegen unit. MCP handlers run blocking I/O and decompilation on Tokio's blocking
pool, keeping the async executor available for other work.

## Bulk output

`Decompiler::decompile_paths_into` and `Decompiler::decompile_jar_into` deliver
owned `DecompileOutput` values to a fallible callback. The existing collecting
APIs remain available and sort their complete results by class name.

Java outputs are emitted in bounded batches. Archive batches contain at most
twice the worker count (capped at 32 entries) and normally at most 8 MiB of
declared uncompressed class bytes; a larger permitted entry occupies its own
batch. Archive readers share the open file and ZIP directory, but have independent
buffered positions, allowing parallel decompression without retaining all raw
class bytes.

Kotlin classes, synthetic implementation classes, and classes originating from
Kotlin source remain available for cross-class reconstruction. Independent
Kotlin source units are rendered in bounded groups and emitted incrementally;
nested declarations and multifile parts stay together. This is not a fixed
process-memory limit: parsed Kotlin implementations must remain resident, and
the collecting APIs necessarily retain all returned source strings.

Callbacks receive Java batches before Kotlin units. Returning an error stops
further emission. Outputs already delivered remain valid if a later input or
callback fails. The CLI uses these callbacks and reuses its output-directory
capability and created parent directories throughout the run.

Low-level clients constructing `CodeAttribute` values can convert instruction
vectors with `.into()`. Constant-pool strings and literal/lambda text use
`Arc<str>`; `.into()` also accepts owned or borrowed strings. Read-only instruction
access continues to use normal slice operations.

## Reproducing measurements

Run the instrumented release benchmark from the repository root:

```sh
cargo bench --bench performance --no-default-features
```

It uses four Rayon workers, warms each workload, and reports the median of seven
samples. The counting allocator is identical between revisions: timed samples
include live-byte accounting, while allocation counts and peak additional live
heap come from a separate invocation. Heap measurements exclude allocator
metadata, reserved pages, native thread stacks, and other process overhead.

Generate a larger archive and compare complete, uninstrumented release CLI runs:

```sh
python tools/benchmark.py --output artifacts/performance/cli \
  --before path/to/before/abyssflower --after target/release/abyssflower
```

This generates 2,048 distinct JVM classes from the checked-in Java fixture,
alternates the two binaries with four Rayon workers, excludes one warmup per
binary, and compares every emitted source hash. Windows process memory is sampled
every 5 ms using `GetProcessMemoryInfo`; Unix uses per-child `wait4` statistics.
The report includes process startup, archive handling, rendering, and file output.

To include the same archive in the Rust heap benchmark, set
`ABYSSFLOWER_BENCH_JAR` to the generated `input.jar`. Each run's JSON output,
executable snapshots, source hashes, and Kotlin comparison logs are kept under
the ignored `artifacts/` directory.
