#!/usr/bin/env python3
"""Generate a large deterministic archive and compare complete CLI runs.

Example: python tools/benchmark.py --output artifacts/performance/cli \
    --before path/to/before.exe --after target/release/abyssflower.exe
No compiler downloads or third-party Python packages are required.
"""
import argparse
import ctypes
import hashlib
import json
import os
import platform
from pathlib import Path
import statistics
import struct
import subprocess
import time
import zipfile

ROOT = Path(__file__).resolve().parent.parent


def rename_class(data, index):
    """Rename constant-pool references while preserving valid class encoding."""
    result = bytearray(data[:10])
    cursor = 10
    entry = 1
    count = struct.unpack_from(">H", data, 8)[0]
    sizes = {3: 4, 4: 4, 5: 8, 6: 8, 7: 2, 8: 2, 9: 4, 10: 4,
             11: 4, 12: 4, 15: 3, 16: 2, 17: 4, 18: 4, 19: 2, 20: 2}
    while entry < count:
        tag = data[cursor]
        result.append(tag)
        cursor += 1
        if tag == 1:
            length = struct.unpack_from(">H", data, cursor)[0]
            cursor += 2
            value = data[cursor:cursor + length].replace(
                b"fixture/ControlFlowFixture", f"bench/Case{index:05d}".encode())
            result.extend(struct.pack(">H", len(value)))
            result.extend(value)
            cursor += length
        else:
            size = sizes[tag]
            result.extend(data[cursor:cursor + size])
            cursor += size
            if tag in (5, 6):
                entry += 1
        entry += 1
    result.extend(data[cursor:])
    return result


def create_archive(path, classes):
    original = (ROOT / "tests/java_classes/fixture/ControlFlowFixture.class").read_bytes()
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=1) as archive:
        for index in range(classes):
            info = zipfile.ZipInfo(f"bench/Case{index:05d}.class", (2026, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            archive.writestr(info, rename_class(original, index), compresslevel=1)


def windows_peak_memory(process):
    from ctypes import wintypes

    class Counters(ctypes.Structure):
        _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD)] + [
            (name, ctypes.c_size_t) for name in (
                "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage",
                "QuotaPagedPoolUsage", "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage",
                "PagefileUsage", "PeakPagefileUsage", "PrivateUsage")]

    get_memory = ctypes.WinDLL("psapi").GetProcessMemoryInfo
    get_memory.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD]
    get_memory.restype = wintypes.BOOL
    peak = 0
    while process.poll() is None:
        counters = Counters()
        counters.cb = ctypes.sizeof(counters)
        if get_memory(wintypes.HANDLE(int(process._handle)), ctypes.byref(counters), counters.cb):
            peak = max(peak, counters.PeakWorkingSetSize)
        time.sleep(0.005)
    return process.returncode, peak


def run(binary, archive, output):
    environment = dict(os.environ, RAYON_NUM_THREADS="4")
    start = time.perf_counter_ns()
    process = subprocess.Popen([str(binary), "--jar", str(archive), "-o", str(output)],
                               cwd=ROOT, env=environment,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if os.name == "nt":
        code, peak = windows_peak_memory(process)
    else:
        _, status, usage = os.wait4(process.pid, 0)
        code = os.waitstatus_to_exitcode(status)
        process.returncode = code
        peak = usage.ru_maxrss * (1 if os.sys.platform == "darwin" else 1024)
    elapsed = time.perf_counter_ns() - start
    if code:
        raise RuntimeError(f"{binary} exited with {code}; output: {output}")
    return {"elapsed_ns": elapsed, "peak_working_set_bytes": peak}


def source_hashes(output):
    return {str(path.relative_to(output)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in output.rglob("*.java")}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True, help="New artifact directory")
    parser.add_argument("--classes", type=int, default=2048)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--after", type=Path)
    args = parser.parse_args()
    if args.classes < 1 or args.repeats < 1:
        parser.error("--classes and --repeats must be positive")
    if bool(args.before) != bool(args.after):
        parser.error("provide both --before and --after")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    archive = output / "input.jar"
    create_archive(archive, args.classes)
    print(f"Archive: {archive}", flush=True)
    if not args.before:
        return
    samples = {"before": [], "after": []}
    expected = None
    for iteration in range(args.repeats + 1):
        for name, binary in (("before", args.before), ("after", args.after)):
            sources = output / f"{name}-{iteration}"
            result = run(binary.resolve(), archive, sources)
            hashes = source_hashes(sources)
            assert len(hashes) == args.classes, f"expected {args.classes} sources, got {len(hashes)}"
            if expected is None:
                expected = hashes
            assert hashes == expected, f"source mismatch in {sources}"
            if iteration:
                samples[name].append(result)
            print(name, iteration, json.dumps(result), flush=True)
    report = {"classes": args.classes, "rayon_threads": 4, "warmup_runs": 1,
              "platform": platform.platform(),
              "before_binary_sha256": hashlib.sha256(args.before.read_bytes()).hexdigest(),
              "after_binary_sha256": hashlib.sha256(args.after.read_bytes()).hexdigest(),
              "input_sha256": hashlib.sha256(archive.read_bytes()).hexdigest(),
              "sources_identical": True, "samples": samples,
              "summary": {name: {key: statistics.median(row[key] for row in rows)
                                  for key in rows[0]} for name, rows in samples.items()}}
    (output / "report.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    (output / "source-hashes.json").write_text(json.dumps(expected, indent=2, sort_keys=True), encoding="utf-8")
    print(json.dumps(report["summary"], indent=2))


if __name__ == "__main__":
    main()
