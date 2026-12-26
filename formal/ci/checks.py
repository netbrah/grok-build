"""Plan selected checks and reconcile their identities against the reviewed manifests."""

import re
import sys
from collections import Counter
from pathlib import Path

CI = Path(__file__).resolve().parent


def records(path, width, header=False):
    with path.open() as rows:
        if header:
            next(rows)
        for number, row in enumerate(rows, start=1 + header):
            fields = row.rstrip("\n").split("\t")
            if len(fields) != width or not all(fields):
                sys.exit(f"FAIL malformed record in {path} at line {number}")
            yield fields


def manifest(name, width):
    rows = list(records(CI / name, width, header=True))
    if not rows:
        sys.exit(f"FAIL empty manifest {name}")
    return rows


def select(tier, only):
    expected = {}
    tasks = []
    seen = set()

    def add(key, label, result, row_tier, task=None):
        if key in seen or row_tier not in {"fast", "deep"}:
            sys.exit(f"FAIL duplicate check or invalid tier for {key}")
        seen.add(key)
        if tier == "deep" or row_tier == "fast":
            expected[label] = result
            if task:
                tasks.append("\t".join(task))

    if only in ("", "kani"):
        for name, harness, mutant, result, row_tier in manifest("kani.tsv", 5):
            label = f"kani {name} {harness}"
            if mutant != "-":
                label += f" mutant {mutant}"
            if result != ("VERIFIED" if mutant == "-" else "CEX"):
                sys.exit(f"FAIL invalid expectation for {label}")
            add(("kani", name), label, result, row_tier, ["kani", name, harness, mutant, result])

    if only in ("", "tlc"):
        cases = manifest("manifest.tsv", 5)
        for model, cfg, result, row_tier, count in sorted(
            cases, key=lambda row: -int(row[4]) if row[4].isdigit() else 0
        ):
            label = f"tlc {model} {cfg} (expect {result})"
            if not re.fullmatch(r"\w+", model) or not re.fullmatch(r"[\w-]+/[\w-]+\.cfg", cfg):
                sys.exit(f"FAIL invalid model or config for {label}")
            if not ((result == "P" and count.isdigit()) or (result == "V" and count == "-")):
                sys.exit(f"FAIL invalid expectation for {label}")
            add(("tlc", model, cfg), label, result, row_tier, ["tlc", model, cfg, result, count])

    if only in ("", "anchors"):
        for model, path, lines, digest, cited, note in manifest("anchors.tsv", 6):
            label = f"anchor {model} {path}:{lines}"
            if not re.fullmatch(r"[0-9a-f]{64}", digest):
                sys.exit(f"FAIL unreviewed {label}")
            add(label, label, "OK", "fast")

    if not expected:
        sys.exit("FAIL no selected checks")
    return tasks, expected


def results(out, only):
    for path in sorted((out / "r").glob("*.tsv")):
        yield from records(path, 4)
    if only in ("", "anchors"):
        for kind, model, location, result, detail in records(out / "logs/anchors.tsv", 5):
            label = f"{kind} {model} {location}"
            verdict = "PASS" if result == "OK" else f"FAIL {result}"
            yield [label, verdict, detail, "python3 formal/ci/anchors.py check"]


def verify(out, tier, only, wall, jobs):
    # Re-read all three manifests. A truncated task file cannot lower coverage.
    tasks, expected = select(tier, only)
    if Counter((out / "tasks").read_text().splitlines()) != Counter(tasks):
        sys.exit("FAIL missing, duplicate or unexpected worker task")
    rows = sorted(results(out, only))
    actual = Counter(row[0] for row in rows)
    missing = set(expected) - actual.keys()
    extra = actual.keys() - set(expected)
    duplicates = {label for label, count in actual.items() if count > 1}
    if missing or extra or duplicates:
        sys.exit(f"FAIL missing {sorted(missing)}, unexpected {sorted(extra)}, duplicate {sorted(duplicates)}")

    failed = killed = mutants = 0
    kinds = Counter()
    print("check\tverdict\tdetail\tcommand")
    for label, verdict, detail, cmd in rows:
        kinds[label.split()[0]] += 1
        result = expected[label]
        if verdict == "PASS" and result != "OK" and detail.split()[:1] != [result]:
            verdict = f"FAIL expected {result}"
        if verdict != "PASS":
            failed += 1
        if result in {"CEX", "V"}:
            mutants += 1
            killed += verdict == "PASS"
        print(label, verdict, detail, cmd, sep="\t")
    print(f"\ntier {tier}: {len(rows)} checks ({kinds['kani']} kani, {kinds['tlc']} tlc, "
          f"{kinds['anchor']} anchors), {failed} failed, mutants killed {killed}/{mutants}, "
          f"wall {wall}s, JOBS={jobs}")
    print(f"logs: {out}/logs")
    return int(bool(failed))


if __name__ == "__main__":
    mode, directory, tier, only, *stats = sys.argv[1:]
    out = Path(directory)
    if mode == "plan":
        tasks, _ = select(tier, only)
        (out / "tasks").write_text("".join(task + "\n" for task in tasks))
    elif mode == "verify":
        sys.exit(verify(out, tier, only, *stats))
    else:
        sys.exit("usage: checks.py plan|verify OUT TIER ONLY [WALL JOBS]")
