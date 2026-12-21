"""Run the recovered source in isolation. Requires a JDK, optionally kotlinc."""
import argparse
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

here = Path(__file__).resolve().parent
parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
parser.add_argument("--kotlinc", type=Path, help="Also run the Kotlin comparison")
args = parser.parse_args()


def run(*command):
    return subprocess.run(command, check=True, stdout=subprocess.PIPE, text=True).stdout


def decompile(name, dest):
    run(args.binary.resolve(), here / name, "-o", dest)


def java_check(dest, body, *sources):
    probe = dest / "Probe.java"
    probe.write_text("class Probe { public static void main(String[] args) {" + body + "} }")
    run("javac", "-d", dest, *sources, probe)
    return run("java", "-cp", dest, "Probe")


flow = """
    for (int n = -3; n <= 10; n++) {
        for (int b = -2; b <= 3; b++) {
            System.out.println(fixture.AndroidFlow.choose(n > b, n, b));
            System.out.println(fixture.AndroidFlow.divide(n, b));
            System.out.println(fixture.AndroidFlow.wide(n, b));
        }
        System.out.println(fixture.AndroidFlow.sum(n));
        System.out.println(fixture.AndroidFlow.table(n));
    }
"""
with TemporaryDirectory() as temp:
    root = Path(temp)
    expected = java_check(root, flow, here / "AndroidFlow.java")
    for name in ("AndroidFlow.class", "flow.dex", "optimized.dex", "container.dex", "flow.cdex",
                 "lambda.dex", "lambda.cdex", "desugared.dex"):
        dest = root / name
        decompile(name, dest)
        is_lambda = (dest / "fixture/Lambda.java").exists()
        got = java_check(dest, "fixture.Lambda.action().run();" if is_lambda else flow,
                         *dest.rglob("*.java"))
        if got != ("OK\n" if is_lambda else expected):
            raise RuntimeError(f"{name} runtime mismatch")
        print(f"{name} matched {len(got.splitlines())} outputs")

    calls = "for (int i=-20; i<=20; i++) System.out.println(fixture.RangeConstructor.create(i).total);"
    reference = java_check(root, calls, here / "RangeConstructor.java")
    dest = root / "range"
    decompile("range.dex", dest)
    if java_check(dest, calls, *dest.rglob("*.java")) != reference:
        raise RuntimeError("range constructor argument mismatch")
    print("range.dex matched 41 outputs")

    branches = """
        double[] values = {Double.NaN, Double.POSITIVE_INFINITY, Double.NEGATIVE_INFINITY,
                           -0.0, 0.0, 1.25, -4.5};
        for (double a : values) for (double b : values) {
            fixture.Branches.calls = 0;
            System.out.println(fixture.Branches.choose(a, b) + " " + fixture.Branches.calls);
        }
        long[] longs = {Long.MIN_VALUE, -1, 0, 1, Long.MAX_VALUE};
        for (long a : longs) for (long b : longs) System.out.println(fixture.Branches.compareLong(a, b));
        for (int i = 0; i < 18; i++) {
            long a = 1L << i;
            for (long b : new long[]{a, 0, -1L, a << 1, a + 262144L})
                System.out.println(fixture.Branches.equal(a, b));
        }
        int[] tags = {0, 8, 16, 33, 64, -5};
        for (int a : tags) for (int b : tags) for (int c : tags)
            System.out.println(fixture.Branches.decode(new int[]{a, b, c, 0}));
    """
    reference = java_check(root, branches, here / "Branches.java")
    dest = root / "branches"
    decompile("branches.dex", dest)
    if java_check(dest, branches, *dest.rglob("*.java")) != reference:
        raise RuntimeError("branch or comparison mismatch")
    print(f"branches.dex matched {len(reference.splitlines())} outputs")

    locks = """
        Object lock = new Object();
        for (String s : new String[]{"-8", "0", "14", "fail", "2000000000000", null}) {
            for (int k : new int[]{0, 1, 2, 3}) {
                fixture.LockedParser.count = 0;
                int got = fixture.LockedParser.parse(lock, s, k);
                System.out.println(got + " " + fixture.LockedParser.count + " " + Thread.holdsLock(lock));
            }
        }
    """
    reference = java_check(root, locks, here / "LockedParser.java")
    dest = root / "locks"
    decompile("locks.dex", dest)
    if java_check(dest, locks, *dest.rglob("*.java")) != reference:
        raise RuntimeError("synchronized return or catch mismatch")
    print(f"locks.dex matched {len(reference.splitlines())} outputs")

    if args.kotlinc:
        enum = root / "enum"
        decompile("priority.dex", enum)
        probe = enum / "EnumProbe.kt"
        probe.write_text('''import fixture.Priority

fun main() {
    for (value in Priority.values()) println("${value.name} ${value.ordinal} ${value.wire} ${value.enabled}")
}
''', encoding="utf-8")

        def run_enum(source, jar):
            run(args.kotlinc, source, probe, "-include-runtime", "-d", jar)
            return run("java", "-jar", jar)

        if run_enum(here / "Priority.kt", enum / "original.jar") != run_enum(
                enum / "fixture/Priority.kt", enum / "recovered.jar"):
            raise RuntimeError("enum constructor argument mismatch")
        print("priority.dex matched 3 enum entries")
        decompile("multi.apk", root / "multi")
        decompile("data.dex", root / "data")
        decompile("data.cdex", root / "compact")
        for group, names in [
            ("multi", ["SafeCallWithElvisFoldingKt"]),
            ("multi", ["A", "ClassCompanionKt"]),
            ("data", ["A", "TwoValParamsKt"]),
            ("compact", ["A", "TwoValParamsKt"]),
            ("container.dex", ["A", "TwoValParamsKt"]),
        ]:
            dest = root / group
            probe = dest / "Probe.kt"
            probe.write_text('fun main() { check(box() == "OK"); println("OK") }\n')
            jar = dest / (names[-1] + ".jar")
            run(args.kotlinc, *(dest / (n + ".kt") for n in names), probe,
                "-include-runtime", "-d", jar)
            if run("java", "-jar", jar).strip() != "OK":
                raise RuntimeError(f"{names[-1]} runtime mismatch")
            print(f"{names[-1]} box() = OK")
