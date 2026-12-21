"""Rebuild the offline Android corpus with JDK 17+, R8 8.9.35 and AAPT2 8.9.1."""
import argparse
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile

here = Path(__file__).resolve().parent
kotlin = here.parent / "kotlin_classes"
parser = argparse.ArgumentParser()
parser.add_argument("--r8", required=True, type=Path)
parser.add_argument("--aapt2", required=True, type=Path)
parser.add_argument("--kotlinc", type=Path, help="Rebuild the Kotlin enum fixture")
args = parser.parse_args()


def run(*args):
    subprocess.run(args, check=True)


with tempfile.TemporaryDirectory() as temp:
    work = Path(temp)
    run("javac", "--release", "8", "-Xlint:-options", "-g", "-d", work, here / "AndroidFlow.java", here / "Lambda.java",
        here / "RangeConstructor.java", here / "Branches.java", here / "LockedParser.java")
    java = work / "fixture/AndroidFlow.class"
    (here / "AndroidFlow.class").write_bytes(java.read_bytes())
    android = ["java", "-cp", args.r8]

    def dex(file, api, *classes, optimize=False):
        tool = "R8" if optimize else "D8"
        out = work / (file + ".zip")
        flags = ["--pg-conf", here / "rules.pro", "--release"] if optimize else ["--debug"]
        if file == "lambda":
            flags.append("--no-desugaring")
        run(*android, "com.android.tools.r8." + tool, "--min-api", str(api), *flags,
            "--output", out, *classes)
        with zipfile.ZipFile(out) as archive:
            return archive.read("classes.dex")

    def put(archive, name, data):
        archive.writestr(zipfile.ZipInfo(name), data, compress_type=zipfile.ZIP_DEFLATED)

    (here / "branches.dex").write_bytes(dex("branches", 21, work / "fixture/Branches.class"))
    if args.kotlinc:
        run(args.kotlinc, here / "Priority.kt", "-d", work)
        (here / "priority.dex").write_bytes(dex("priority", 21, work / "fixture/Priority.class"))
    (here / "locks.dex").write_bytes(dex("locks", 21, work / "fixture/LockedParser.class"))
    (here / "range.dex").write_bytes(dex("range", 21, work / "fixture/RangeConstructor.class"))
    (here / "flow.dex").write_bytes(dex("flow", 21, java))
    (here / "optimized.dex").write_bytes(dex("optimized", 28, java, optimize=True))
    (here / "lambda.dex").write_bytes(dex("lambda", 26, work / "fixture/Lambda.class"))
    (here / "desugared.dex").write_bytes(dex("desugared", 21, work / "fixture/Lambda.class"))
    (here / "data.dex").write_bytes(dex("data", 28, *sorted((kotlin / "data_class").glob("*.class"))))
    main_list = work / "main-dex-list.txt"
    main_list.write_text("fixture/AndroidFlow.class\n", encoding="ascii")
    container = work / "container.zip"
    run("java", "-Dcom.android.tools.r8.dexContainerExperiment=true", "-cp", args.r8,
        "com.android.tools.r8.D8", "--min-api", "21", "--main-dex-list", main_list,
        "--output", container, here / "flow.dex", here / "data.dex")
    with zipfile.ZipFile(container) as archive:
        buf = archive.read("classes.dex")
        second_header = int.from_bytes(buf[32:36], "little")
        assert buf[:8] == buf[second_header:second_header + 8] == b"dex\n041\0"
        (here / "container.dex").write_bytes(buf)
    run(sys.executable, here / "compact_fixture.py")
    recovery = ("inline_reified", "enum_exhaustive_when", "generic_function", "suspend_interface",
                "default_constructor", "iterator_loop")
    classes = [file for name in recovery for file in sorted((kotlin / name).glob("*.class"))]
    (here / "recovery.dex").write_bytes(dex("recovery", 28, *classes))
    first = dex("first", 24, kotlin / "companion/A.class", kotlin / "companion/ClassCompanionKt.class", *sorted((kotlin / "safe_call").glob("*.class")))
    second = dex("second", 28, kotlin / "companion/A$Companion.class", java,
                 here.parent / "java_classes/fixture/ControlFlowFixture.class")
    run(args.aapt2, "compile", "--dir", here / "res", "-o", work / "r.zip")
    run(args.aapt2, "link", "-o", work / "resources.apk", "--manifest", here / "AndroidManifest.xml", work / "r.zip")
    with zipfile.ZipFile(here / "multi.apk", "w") as apk, zipfile.ZipFile(work / "resources.apk") as res:
        put(apk, "classes2.dex", second)
        put(apk, "classes.dex", first)
        for name in res.namelist():
            put(apk, name, res.read(name))
