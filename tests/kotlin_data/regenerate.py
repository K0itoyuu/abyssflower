#!/usr/bin/env python3
"""Fetch pinned JetBrains test data and rebuild the checked-in JVM fixtures."""

import argparse
import hashlib
import json
import shutil
import subprocess
import tempfile
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


DATA = Path(__file__).resolve().parent
ROOT = DATA.parent.parent
CLASSES = ROOT / "tests" / "kotlin_classes"


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.sha256(stream.read()).hexdigest()


def read_checksums(path):
    return dict(line.split("  ", 1)[::-1] for line in path.read_text().splitlines())


def verify_files(root, checksums):
    for name, expected in checksums.items():
        path = root / name
        if not path.is_file() or sha256(path) != expected:
            raise RuntimeError(f"Missing or modified fixture: {path}")


def download(url, path, expected, proxy):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".download")
    print(f"Downloading {url}", flush=True)
    try:
        subprocess.run(
            [
                "curl", "--fail", "--location", "--silent", "--show-error",
                "--retry", "3", "--connect-timeout", "20", "--max-time", "180",
                "--proxy", proxy, "--noproxy", "",
                "--output", str(temporary), url,
            ],
            check=True,
        )
        if sha256(temporary) != expected:
            raise RuntimeError(f"SHA-256 mismatch: {url}")
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--download", action="store_true", help="Refresh official sources first")
    parser.add_argument("--verify", action="store_true", help="Only check source and class hashes")
    parser.add_argument("--check", action="store_true", help="Rebuild and compare without replacing classes")
    parser.add_argument("--proxy", default="http://localhost:7897", help="HTTP proxy for all downloads")
    args = parser.parse_args()
    if args.verify and (args.download or args.check):
        parser.error("--verify cannot be combined with --download or --check")

    manifest = json.loads((DATA / "manifest.json").read_text())
    source_hashes = read_checksums(DATA / "sources.sha256")
    expected_sources = set(manifest["fixtures"].values()) | {
        "LICENSE.txt", "NOTICE.txt", "COPYRIGHT.txt",
    }
    if set(source_hashes) != expected_sources:
        raise RuntimeError("Source checksums do not match the manifest and license files")

    if args.download:
        base = f"https://raw.githubusercontent.com/JetBrains/kotlin/{manifest['revision']}"
        for name, expected in source_hashes.items():
            upstream = f"compiler/testData/{name}" if name.startswith("codegen/") else f"license/{name}"
            download(f"{base}/{upstream}", DATA / name, expected, args.proxy)
    verify_files(DATA, source_hashes)
    if set(DATA.rglob("*.kt")) != {DATA / name for name in manifest["fixtures"].values()}:
        raise RuntimeError("Unlisted Kotlin sources in the fixture directory")

    class_hashes = read_checksums(DATA / "classes.sha256")
    if args.verify:
        verify_files(CLASSES, class_hashes)
        actual = {p.relative_to(CLASSES).as_posix() for p in CLASSES.rglob("*") if p.is_file()}
        if actual != set(class_hashes):
            raise RuntimeError("Unlisted files in the compiled fixture directory")
        print(f"Verified {len(manifest['fixtures'])} official sources and {len(class_hashes)} classes")
        return

    compiler = ROOT / "kotlinc"
    if not (compiler / "lib" / "kotlin-compiler.jar").is_file():
        version = manifest["compiler_version"]
        archive = ROOT / "kotlin-compiler.zip"
        if not archive.is_file() or sha256(archive) != manifest["compiler_sha256"]:
            download(
                f"{manifest['repository']}/releases/download/v{version}/kotlin-compiler-{version}.zip",
                archive, manifest["compiler_sha256"], args.proxy,
            )
        with zipfile.ZipFile(archive) as distribution:
            distribution.extractall(ROOT)

    command = ["java", "-cp", str(compiler / "lib" / "kotlin-compiler.jar"),
               "org.jetbrains.kotlin.cli.jvm.K2JVMCompiler"]
    version = subprocess.run(command + ["-version"], capture_output=True, text=True, check=True)
    if f"kotlinc-jvm {manifest['compiler_version']} " not in version.stdout + version.stderr:
        raise RuntimeError("Cached kotlinc has the wrong version; remove kotlinc/ and retry")

    target = ROOT / "target"
    target.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="kotlin-fixtures-", dir=target) as temporary:
        staged = Path(temporary)

        def compile_case(item):
            name, source = item
            print(f"Compiling {name}: {source}", flush=True)
            result = subprocess.run(
                command + ["-kotlin-home", str(compiler), "-Xjdk-release=8", "-no-reflect",
                           "-module-name", name, "-d", str(staged / name),
                           (DATA / source).relative_to(ROOT).as_posix()],
                cwd=ROOT, capture_output=True, text=True, encoding="utf-8",
            )
            if result.returncode:
                raise RuntimeError(f"Compilation failed for {name}:\n{result.stdout}{result.stderr}")
            if not list((staged / name).rglob("*.class")):
                raise RuntimeError(f"Compiler emitted no classes for {name}")

        with ThreadPoolExecutor(max_workers=2) as pool:
            list(pool.map(compile_case, manifest["fixtures"].items()))

        generated = {
            path.relative_to(staged).as_posix(): sha256(path)
            for path in sorted(staged.rglob("*.class"))
        }
        if args.check:
            if generated != class_hashes:
                raise RuntimeError("Rebuilt classes differ from classes.sha256")
            verify_files(CLASSES, generated)
            print(f"Reproduced {len(generated)} classes byte for byte")
            return

        # Replace the dedicated corpus only after every official case compiles.
        if CLASSES.exists():
            shutil.rmtree(CLASSES)
        for name in generated:
            destination = CLASSES / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(staged / name, destination)
        (DATA / "classes.sha256").write_text(
            "".join(f"{digest}  {name}\n" for name, digest in generated.items()), encoding="utf-8",
        )
        print(f"Rebuilt {len(manifest['fixtures'])} official cases: {len(generated)} classes")


if __name__ == "__main__":
    main()
