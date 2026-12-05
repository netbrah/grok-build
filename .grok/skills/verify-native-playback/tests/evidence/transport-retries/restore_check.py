#!/usr/bin/env python3
"""Run the final regression tests against the base, then restore the exact fix."""
from pathlib import Path
import subprocess
import sys

SKILL = Path(__file__).resolve().parents[3]
REPO = SKILL.parents[2]
BASE = '53d8b7a4'
PATHS = [SKILL / 'helpers/trace_adapter.py', SKILL / 'scripts/verify.py']
COMMAND = [sys.executable, '-B', '-m', 'unittest', 'discover', '-s', 'tests',
           '-p', 'test_transport_retries.py', '-v']


def main():
    fixed = {path: path.read_bytes() for path in PATHS}
    base = {path: subprocess.check_output(['git', '-C', str(REPO), 'show',
                                          BASE + ':' + str(path.relative_to(REPO))]) for path in PATHS}
    try:
        for path, content in base.items():
            path.write_bytes(content)
        red = subprocess.run(COMMAND, cwd=SKILL, capture_output=True, timeout=30)
        Path(__file__).with_name('restore-red.log').write_bytes(red.stdout + red.stderr)
        if red.returncode == 0 or b'FAIL: test_sol_retries_are_visible_without_model_turns' not in red.stderr:
            raise AssertionError('base did not fail the regression')
        print(f'restore red exit={red.returncode}')
    finally:
        for path, content in fixed.items():
            path.write_bytes(content)
    assert all(path.read_bytes() == content for path, content in fixed.items())
    green = subprocess.run(COMMAND, cwd=SKILL, capture_output=True, timeout=30)
    Path(__file__).with_name('restore-green.log').write_bytes(green.stdout + green.stderr)
    print(f'restore green exit={green.returncode}')
    assert green.returncode == 0


if __name__ == '__main__':
    main()
