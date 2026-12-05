#!/usr/bin/env python3
"""Restore the base parser for a regression check, then restore the fixed bytes."""
import os
from pathlib import Path
import subprocess
import sys

SKILL = Path(__file__).resolve().parents[3]
FILES = ("helpers/evidence.py", "helpers/trace_adapter.py", "scripts/verify.py")
BASE = "bbb32977"
EVIDENCE = Path(__file__).resolve().parent
RUN = "/Users/palanisd/k5s6-verification-evidence/PR36-4adb4a24-final-20261205T162930Z/live/20261205T163728.699859Z-PR36-4adb4a24-final"
U3 = "/Users/palanisd/k5s6-verification-evidence/20261203T205216.434762Z-U3-d722f53e"


def command(args, name):
    with (EVIDENCE / name).open("w") as output:
        return subprocess.run([sys.executable, "-B", *args], cwd=SKILL, stdout=output,
                              stderr=subprocess.STDOUT, env=dict(os.environ, TMPDIR=str(EVIDENCE / "tmp"))).returncode


def main():
    fixed = {name: (SKILL / name).read_bytes() for name in FILES}
    try:
        for name in FILES:
            original = subprocess.check_output(["git", "show", f"{BASE}:.grok/skills/verify-native-playback/{name}"], cwd=SKILL)
            (SKILL / name).write_bytes(original)
        red = command(["-m", "unittest", "discover", "-s", "tests", "-p", "test_sse.py"], "restore-red.log")
        baseline = command(["tests/evidence/sse/reevaluate.py", RUN], "baseline-pr36.log")
        u3 = command(["tests/evidence/sse/reevaluate.py", "--trace-only", U3], "baseline-u3.json")
    finally:
        for name, data in fixed.items():
            (SKILL / name).write_bytes(data)
    green = command(["-m", "unittest", "discover", "-s", "tests", "-p", "test_sse.py"], "restore-green.log")
    intact = all((SKILL / name).read_bytes() == data for name, data in fixed.items())
    print(f"baseline tests exit={red}; baseline PR36 exit={baseline}; baseline U3 exit={u3}; restored tests exit={green}; fixed bytes restored={intact}")
    if (red, baseline, u3, green, intact) != (1, 1, 0, 0, True):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
