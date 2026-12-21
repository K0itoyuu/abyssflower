#!/usr/bin/env python3
"""Decompile, recompile, and run every official Kotlin fixture without downloads."""

import argparse
import base64
import difflib
import hashlib
import json
import os
import re
import shutil
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


DATA = Path(__file__).resolve().parent
ROOT = DATA.parent.parent
TOKEN = re.compile(
    r'"""[\s\S]*?"""|"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\])*\'|`[^`]*`'
    r'|//[^\n]*|/\*[\s\S]*?\*/|[A-Za-z_$][\w$]*|\d+(?:\.\d+)?|[^\s]'
)

# Exercise declarations that the upstream box() may have already inlined away.
PROBES = {
    "inline_reified": 'if (isNullable<String?>() && !isNullable<String>()) "OK" else "fail"',
    "default_arguments": 'if (7.foo(b = "x") == 1 && 7.foo(9, "y") == 9) "OK" else "fail"',
    "safe_call": 'if (test(null, null, "C") == "C" && test("A", "B", "C") == "A" && test(null, "B", "C") == "C") "OK" else "fail"',
    "enum_when": 'if (obj.f(E.OK) == "OK" && obj.f(E.NOT_OK) == "NOT OK") "OK" else "fail"',
    "generic_function": 'run { test()(); "OK" }',
    "iterator_loop": '''run {
        var iteratorCalls = 0
        val values = object : Iterable<Int> {
            override fun iterator(): Iterator<Int> {
                iteratorCalls++
                return listOf(1, 2, 3).iterator()
            }
        }
        var sum = 0
        values.myForEach { sum += it }
        var repeats = 0
        myRepeat(0) { repeats += 100 }
        myRepeat(3) { repeats += it }
        val nonLocal = run {
            values.myForEach { size -> myRepeat(size) { return@run "done" } }
            "fail"
        }
        if (iteratorCalls == 2 && sum == 6 && repeats == 3 && nonLocal == "done") "OK" else "fail"
    }''',
}

# Compile variations in the report directory; vendored official inputs stay unchanged.
INPUT_VARIANTS = {
    "range_loop": {
        "null_input": ('listOf("abcde")', 'null'),
        "empty_input": ('listOf("abcde")', 'emptyList()'),
        "failed_predicate": ('listOf("abcde")', 'listOf("wrong")'),
        "single_evaluation": (
            'fun foo(): List<String>? = listOf("abcde")',
            'var calls = 0\nfun foo(): List<String>? = if (++calls == 1) listOf("abcde") else null',
        ),
    },
    "iterator_loop": {
        "empty_input": ('listOf(1).myForEach', 'emptyList<Int>().myForEach'),
        "zero_repeats": ('listOf(1).myForEach', 'listOf(0).myForEach'),
        "later_nonlocal_return": ('listOf(1).myForEach', 'listOf(0, 2).myForEach'),
    },
}


def tokens(text):
    return [match.group() for match in TOKEN.finditer(text)
            if not match.group().startswith(("//", "/*"))]


def run(command, log, cwd=ROOT):
    result = subprocess.run(command, cwd=cwd, capture_output=True, text=True, encoding="utf-8")
    log.write_text(result.stdout + result.stderr, encoding="utf-8")
    return result


def write_report(report, output):
    rows = ["# Kotlin corpus comparison", "", "The source column compares tokens after removing comments and whitespace.",
            "Compilation and runtime results are measured separately; text differences alone are not semantic failures.", "",
            "| Fixture / source diff | Source differs | Recompiles | box() matches | Call probe matches |",
            "| --- | --- | --- | --- | --- |"]
    status = lambda value: "yes" if value else "no"
    for case in report["cases"] + report.get("variants", []):
        name = case["fixture"]
        artifact = case.get("artifact_path", name)
        if "variant" in case:
            name += ": " + case["variant"]
        decompiled = sorted((output / artifact / "decompiled").rglob("*.kt"))
        reference = output / case["reference_source"] if "reference_source" in case else DATA / case["source"]
        original = reference.read_text(encoding="utf-8")
        recovered = "\n".join(path.read_text(encoding="utf-8") for path in decompiled)
        difference = difflib.unified_diff(original.splitlines(keepends=True), recovered.splitlines(keepends=True),
                                          fromfile=case["source"], tofile=f"{name}/decompiled")
        (output / artifact / "source.diff").write_text("".join(difference), encoding="utf-8")
        probe = status(case["probe_matches"]) if "probe_matches" in case else "—"
        rows.append(f"| [{name}]({artifact}/source.diff) | {status(not case['tokens_equal'])} | "
                    f"[{status(case['compiles'])}]({artifact}/compile.log) | {status(case['equivalent'])} | {probe} |")
    rows.extend(["", "```json", json.dumps(report["summary"], indent=2), "```", ""])
    (output / "report.md").write_text("\n".join(rows), encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target" / "debug" /
                        ("abyssflower.exe" if os.name == "nt" else "abyssflower"))
    parser.add_argument("--output", type=Path, required=True, help="New directory for outputs and report")
    parser.add_argument("--baseline", type=Path, help="Earlier report.json to compare counts")
    parser.add_argument("--fixtures", nargs="+", help="Compare only these manifest fixture names")
    parser.add_argument("--compiler-classpath", help="Use an installed Kotlin compiler and its dependencies")
    parser.add_argument("--stdlib", type=Path, help="Kotlin standard library for --compiler-classpath")
    parser.add_argument("--d8", type=Path, help="Convert each input to DEX with this R8 jar before decompilation")
    parser.add_argument("--variants", action="store_true", help="Also exercise loop inputs and evaluation counts")
    args = parser.parse_args()
    if bool(args.compiler_classpath) != bool(args.stdlib):
        parser.error("--compiler-classpath and --stdlib must be used together")
    output = args.output.resolve()
    output.mkdir(parents=True)
    binary = output / args.binary.name
    shutil.copy2(args.binary, binary)
    manifest = json.loads((DATA / "manifest.json").read_text())
    fixtures = manifest["fixtures"]
    if args.fixtures:
        fixtures = {name: fixtures[name] for name in args.fixtures}
    compiler = ROOT / "kotlinc"
    compiler_command = ["java", "-cp", str(compiler / "lib" / "kotlin-compiler.jar"),
                        "org.jetbrains.kotlin.cli.jvm.K2JVMCompiler", "-kotlin-home", str(compiler),
                        "-Xjdk-release=8", "-no-reflect"]
    stdlib = compiler / "lib" / "kotlin-stdlib.jar"
    if args.compiler_classpath:
        stdlib = args.stdlib.resolve()
        compiler_command = ["java", "-cp", args.compiler_classpath,
                            "org.jetbrains.kotlin.cli.jvm.K2JVMCompiler", "-no-stdlib", "-no-reflect",
                            "-classpath", str(stdlib), "-Xjdk-release=8"]
    tools = output / "tools"
    tools.mkdir()
    subprocess.run(["javac", "--release", "8", "-Xlint:-options", "-d", str(tools),
                    str(DATA / "tools" / "BoxRunner.java")], check=True)
    runner = ["java", "-cp", os.pathsep.join([str(tools), str(stdlib)]),
              "BoxRunner"]

    def box_result(classes, log, entry_point="box"):
        result = run(runner + [str(classes), entry_point], log)
        if result.returncode:
            return {"success": False}
        encoded = next(line.removeprefix("ABYSSFLOWER_BOX:") for line in result.stdout.splitlines()
                       if line.startswith("ABYSSFLOWER_BOX:"))
        return {"success": True, "result": base64.b64decode(encoded).decode("utf-8")}

    def compare_fixture(name, source, original, case, reference_source, probe=None):
        case.mkdir(parents=True, exist_ok=True)
        decompiled = case / "decompiled"
        bytecode = original
        if args.d8:
            dex_dir = case / "dex"
            dex_dir.mkdir()
            conversion = run(["java", "-cp", str(args.d8.resolve()), "com.android.tools.r8.D8",
                              "--min-api", "28", "--output", str(dex_dir)]
                             + [str(path) for path in sorted(original.rglob("*.class"))], case / "d8.log")
            if conversion.returncode:
                raise RuntimeError(f"D8 conversion failed for {name} in {case}")
            bytecode = dex_dir / "classes.dex"
        mode = "--kotlin" if args.d8 else "--auto"
        result = run([str(binary), mode, "--output", str(decompiled), str(bytecode)],
                     case / "decompile.log")
        record = {"fixture": name, "source": source, "decompiled": result.returncode == 0}
        generated = sorted(decompiled.rglob("*.kt"))
        record["kotlin_files"] = len(generated)
        record["tokens_equal"] = tokens(reference_source.read_text(encoding="utf-8")) == tokens(
            "\n".join(path.read_text(encoding="utf-8") for path in generated))
        record["original_box"] = box_result(original, case / "original-box.log")
        if not record["decompiled"] or not generated:
            record.update(compiles=False, equivalent=False)
            return record
        recompiled = case / "recompiled"
        compilation_sources = list(generated)
        if probe is not None:
            probe_file = case / "ConsistencyProbe.kt"
            probe_file.write_text(f"fun consistencyProbe(): String = {probe}\n", encoding="utf-8")
            reference = case / "reference-probe"
            reference_compilation = run(compiler_command + ["-d", str(reference), str(reference_source), str(probe_file)], case / "reference-probe-compile.log")
            if reference_compilation.returncode:
                raise RuntimeError(f"Invalid reference probe for {name}; see {case}")
            record["original_probe"] = box_result(reference, case / "original-probe.log", "consistencyProbe")
            compilation_sources.append(probe_file)
        compilation = run(compiler_command + ["-module-name", name, "-d", str(recompiled)] +
                          [str(path) for path in compilation_sources], case / "compile.log")
        record["compiles"] = compilation.returncode == 0
        record["compiler_errors"] = [line for line in compilation.stdout.splitlines() +
                                     compilation.stderr.splitlines() if "error:" in line]
        if record["compiles"]:
            record["decompiled_box"] = box_result(recompiled, case / "decompiled-box.log")
            if probe is not None:
                record["decompiled_probe"] = box_result(recompiled, case / "decompiled-probe.log", "consistencyProbe")
                record["probe_matches"] = record["decompiled_probe"] == record["original_probe"] and record["original_probe"]["success"]
        record["equivalent"] = record.get("decompiled_box") == record["original_box"] and \
            record["original_box"]["success"]
        print(f"{name}: compiles={record['compiles']}, box_matches={record['equivalent']}", flush=True)
        return record

    def compare_case(item):
        name, source = item
        return compare_fixture(name, source, ROOT / "tests" / "kotlin_classes" / name,
                               output / name, DATA / source, PROBES.get(name))

    def compare_variant(item):
        name, variant, replacement = item
        source = fixtures[name]
        case = output / "variants" / name / variant
        case.mkdir(parents=True)
        reference = case / Path(source).name
        content = (DATA / source).read_text(encoding="utf-8")
        needle, value = replacement
        if content.count(needle) != 1:
            raise RuntimeError(f"Variant input must have exactly one replacement site: {name}/{variant}")
        reference.write_text(content.replace(needle, value), encoding="utf-8")
        original = case / "original"
        compilation = run(compiler_command + ["-d", str(original), str(reference)], case / "input-compile.log")
        if compilation.returncode:
            raise RuntimeError(f"Could not compile variant: {name}/{variant}")
        record = compare_fixture(name, source, original, case, reference)
        record.update(variant=variant, artifact_path=case.relative_to(output).as_posix(),
                      reference_source=reference.relative_to(output).as_posix())
        return record

    with ThreadPoolExecutor(max_workers=2) as pool:
        cases = list(pool.map(compare_case, fixtures.items()))
        variants = list(pool.map(compare_variant, [
            (name, variant, replacement)
            for name in fixtures for variant, replacement in INPUT_VARIANTS.get(name, {}).items()
        ])) if args.variants else []
    total = len(cases)
    summary = {
        "cases": total,
        "decompiled": sum(case["decompiled"] for case in cases),
        "source_token_differences": sum(not case["tokens_equal"] for case in cases),
        "recompile_successes": sum(case["compiles"] for case in cases),
        "recompile_failures": sum(not case["compiles"] for case in cases),
        "box_matches": sum(case["equivalent"] for case in cases),
        "box_mismatches": sum(case["compiles"] and not case["equivalent"] for case in cases),
        "original_box_failures": sum(not case["original_box"]["success"] for case in cases),
        "probe_cases": sum(case["fixture"] in PROBES for case in cases),
        "probe_matches": sum(case.get("probe_matches", False) for case in cases),
        "input_variants": len(variants),
        "input_variant_matches": sum(case["equivalent"] for case in variants),
    }
    report = {"revision": manifest["revision"], "compiler_version": manifest["compiler_version"],
              "decompiler_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(), "summary": summary, "cases": cases,
              "variants": variants}
    if args.compiler_classpath:
        version = run(compiler_command + ["-version"], output / "compiler.log")
        report["recompiler"] = next((line for line in (version.stdout + version.stderr).splitlines()
                                     if "kotlinc-jvm" in line), "unknown")
    if args.d8:
        report["d8_sha256"] = hashlib.sha256(args.d8.read_bytes()).hexdigest()
    if args.baseline:
        baseline = json.loads(args.baseline.read_text())
        report["baseline"] = baseline["summary"]
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    write_report(report, output)
    print(json.dumps(summary, indent=2))
    print(f"Report: {output / 'report.json'}")


if __name__ == "__main__":
    main()
