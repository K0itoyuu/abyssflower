# Kotlin TestData comparison

Measured on Windows with the 29 cases in `manifest.json`, the official Kotlin
2.2.0 compiler, and JVM 8 output. The original 66 class files and vendored source
hashes remain unchanged.

| Measurement | Initial baseline | Previous iteration | Current |
| --- | ---: | ---: | ---: |
| Successful decompilation | 29 / 29 | 29 / 29 | 29 / 29 |
| Different source tokens, ignoring comments and whitespace | 29 / 29 | 29 / 29 | 29 / 29 |
| Recompiled successfully | 0 / 29 | 26 / 29 | 29 / 29 |
| Failed to recompile | 29 / 29 | 3 / 29 | 0 / 29 |
| Matching original `box()` result | 0 / 29 | 26 / 29 | 29 / 29 |
| Runtime mismatches among recompiled cases | 0 / 0 | 0 / 26 | 0 / 29 |
| Additional client probes matched | Not measured | 5 / 5 | 6 / 6 |
| Input variants matched | Not measured | Not measured | 7 / 7 |

Every original `box()` returned `OK`. Candidate runtime classpaths contain the
recompiled outputs and Kotlin standard library; they do not contain the original
fixture classes. Client probes are compiled against the original source and
decompiled source independently, so compiler inlining in the checked-in `box()`
cannot conceal errors in the recovered declarations.

Text differences include explicit types, different equivalent expression forms,
declaration order, and splitting a source file into multiple source units. They
are counted separately from compilation and runtime failures. A matching `box()`
and the selected probes do not prove equivalence for every possible input.

The improvements resolve Kotlin members through a shared metadata index before
rendering expressions, recover enum labels from their actual mapping initializer,
derive counted-loop bounds and increments from control flow, bind reused local
slots to their source names, preserve values through expression branches, and
process nested lambda bootstraps in dependency order. They also recover named
default arguments, singleton/property access, nested declarations, suspend
implementation methods, and reified type tests.

The follow-up repairs address the three cases that previously failed:

| Case | Recovery change |
| --- | --- |
| `bounded_generics` | Resolve anonymous constructor expressions in method bodies, extend delayed inline debug scopes to their initializers, and render usable erased collection types. |
| `range_loop` | Include terminal paths in the lexical loop body and name duplicated nullable values so the provider is evaluated once. |
| `iterator_loop` | Preserve non-local return paths, reuse the already-created iterator, and render star-projected `Iterable` casts. |

The iterator client probe uses an `Iterable` that counts calls to `iterator()`,
checks zero and multiple repetitions, and executes a non-local return through
nested inline calls. Seven input variants also exercise null and empty inputs,
failed predicates, a stateful nullable provider, zero repetitions, and a later
successful return after an earlier iteration does nothing. Variant files are
generated only in the report directory; official source and class hashes stay
unchanged.

Reproduce with the commands in [README.md](README.md). This run's generated
reports are under `artifacts/kotlin-audit/before/` (initial),
`artifacts/kotlin-audit/final/` (previous iteration), and
`artifacts/kotlin-audit/remaining-final/` (current) at the repository root. They
include each case's decompiled Kotlin, compiler diagnostics, runtime logs, and
source diff. Current validation also passes 43 Kotlin integration tests, both
Rust feature configurations, formatting, and Clippy. The existing Windows test
`tests::refuses_output_through_link_outside_root` is excluded because this
environment lacks the privilege to create directory symlinks.
