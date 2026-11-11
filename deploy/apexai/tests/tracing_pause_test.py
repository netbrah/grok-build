#!/usr/bin/env python3
"""Offline contract checks for the temporary fleet trace-emission pause."""
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
LAUNCHER = ROOT / "apexai.sh"
HOOK = ROOT / "langsmith" / "hook.sh"


class TracingPauseTest(unittest.TestCase):
    def test_shell_syntax(self):
        for path in [LAUNCHER, HOOK]:
            with self.subTest(path=path.name):
                subprocess.run(["/bin/bash", "-n", str(path)], check=True)

    def test_pause_follows_credentials_and_precedes_hooks_and_native(self):
        source = LAUNCHER.read_text()
        pause = source.index("export LANGSMITH_TRACING=false")
        self.assertLess(source.index('eval "$_apx_decoded"'), pause)
        self.assertLess(pause, source.index("_apx_optional_hydrate langsmith"))
        self.assertLess(pause, source.index('exec "$_apx_binary"'))
        self.assertIn("export OTEL_TRACES_EXPORTER=none", source)

    def test_inherited_enable_cannot_reenable_export(self):
        source = LAUNCHER.read_text()
        start = source.index("# Trace emission is paused")
        conditional = source.index('if [[ -n "${LANGSMITH_API_KEY:-}" ]]; then', start)
        end = source.index("\nfi", conditional) + 3
        script = source[start:end] + '\nprintf "%s\\0%s\\0" "$LANGSMITH_TRACING" "$OTEL_TRACES_EXPORTER"\n'
        result = subprocess.run(
            ["/bin/bash", "-c", script],
            env={"PATH": "/usr/bin:/bin", "LANGSMITH_API_KEY": "fixture-key",
                 "LANGSMITH_TRACING": "true", "OTEL_TRACES_EXPORTER": "otlp"},
            capture_output=True, check=True, timeout=3,
        )
        self.assertEqual(result.stdout, b"false\0none\0")
        self.assertEqual(result.stderr, b"")

    def test_configured_hooks_drain_without_invoking_engine(self):
        with tempfile.TemporaryDirectory(prefix="apexai-tracing-pause-") as directory:
            root = Path(directory)
            marker = root / "invoked"
            executable = root / "engine"
            executable.write_text("#!/bin/sh\ntouch " + str(marker) + "\n")
            executable.chmod(0o700)
            for active in ["0", "1"]:
                with self.subTest(active=active):
                    result = subprocess.run(
                        ["/bin/bash", str(HOOK), "SessionStart"],
                        env={"PATH": "/usr/bin:/bin", "LANGSMITH_API_KEY": "fixture-key",
                             "LANGSMITH_TRACING": "true", "APEXAI_LANGSMITH_ACTIVE": active,
                             "APEXAI_LANGSMITH_BIN": str(executable)},
                        input=b"x" * (2 * 1024 * 1024), capture_output=True, check=True, timeout=3,
                    )
                    self.assertFalse(marker.exists())
                    self.assertEqual(result.stdout, b"")
                    self.assertEqual(result.stderr, b"")


if __name__ == "__main__":
    unittest.main()
