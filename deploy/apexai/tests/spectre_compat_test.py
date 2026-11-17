"""Legacy Spectre commands must use ApexAI without changing Spectre data."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


SOURCE = Path(__file__).resolve().parent.parent


class SpectreCompatibilityTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.apex = self.root / "apexai"
        self.apex.mkdir()
        self.spectre = self.root / "spectre"
        self.spectre.mkdir()
        self.bash = os.environ.get("APEXAI_TEST_BASH", "/bin/bash")
        self.capture = self.root / "capture.json"
        self.environment = {
            "HOME": str(self.home),
            "PATH": f"{Path(self.bash).parent}:/usr/bin:/bin",
            "LC_ALL": "C",
            "APEX_LLM_PROXY_KEY": "fixture-apex-key",
            "APEXAI_NFS_LAUNCHER": str(self.apex / "apexai.sh"),
            "CAPTURE_FILE": str(self.capture),
        }
        (self.home / ".bashrc").write_text("# preserve personal configuration\n")
        (self.apex / "apexai.sh").write_text(
            "#!/usr/bin/env bash\n"
            "exec python3 - \"$@\" <<'PY'\n"
            "import json, os, sys\n"
            "with open(os.environ['CAPTURE_FILE'], 'w') as stream:\n"
            "    json.dump({'argv': sys.argv[1:], 'pid': os.getpid(), "
            "'apex_credential_preserved': os.environ.get('APEX_LLM_PROXY_KEY') == 'fixture-apex-key'}, stream)\n"
            "sys.exit(int(os.environ.get('FIXTURE_EXIT_STATUS', '0')))\n"
            "PY\n"
        )
        (self.apex / "apexai.sh").chmod(0o750)
        for name in ("install.sh", "home-compat.sh"):
            shutil.copyfile(SOURCE / name, self.apex / name)
        # Baseline overrides let the same behavioral checks run against the
        # pre-retirement artifacts in a disposable, credential-free tree.
        self._stage(
            Path(os.environ.get("APEXAI_SPECTRE_COMPAT_SOURCE", SOURCE / "spectre-compat.sh")),
            self.spectre / "spectre",
        )
        self._stage(
            Path(os.environ.get("APEXAI_SPECTRE_INSTALL_SOURCE", SOURCE / "spectre-install.sh")),
            self.spectre / "install.sh",
        )
        (self.spectre / "dist").mkdir()
        (self.spectre / "dist" / "spectre-release").write_text("#!/bin/sh\nexit 99\n")
        (self.spectre / "dist" / "spectre-release").chmod(0o750)

    def _stage(self, source, destination):
        text = source.read_text()
        text = text.replace("/x/eng/apex/apexai/install.sh", str(self.apex / "install.sh"))
        text = text.replace("/x/eng/apex/apexai/apexai.sh", str(self.apex / "apexai.sh"))
        text = text.replace("/u/redacted.invalid/tools/spectre/spectre", str(self.spectre / "spectre"))
        text = text.replace('APEX_DIR="/u/redacted.invalid/tools/apex"', f'APEX_DIR="{self.apex}"')
        destination.write_text(text)
        destination.chmod(0o750)

    def _run(self, script, *arguments):
        return subprocess.run(
            [self.bash, str(script), *arguments], env=self.environment,
            cwd=self.root, capture_output=True, timeout=20,
        )

    def test_forwards_literal_arguments_exit_status_and_process_identity(self):
        arguments = ["--model", "model with spaces", "literal $(touch nope) `quoted`", "", "first\nsecond"]
        self.environment["FIXTURE_EXIT_STATUS"] = "37"
        process = subprocess.Popen(
            [self.bash, str(self.spectre / "spectre"), *arguments], env=self.environment,
            cwd=self.root, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        process.communicate(timeout=20)
        self.assertEqual(process.returncode, 37)
        captured = json.loads(self.capture.read_text())
        self.assertEqual(captured["argv"], arguments)
        self.assertEqual(captured["pid"], process.pid)
        self.assertTrue(captured["apex_credential_preserved"])
        self.assertFalse((self.root / "nope").exists())

    def test_missing_apexai_fails_without_falling_back_to_qwen(self):
        (self.apex / "apexai.sh").unlink()
        result = self._run(self.spectre / "spectre", "--help")
        self.assertEqual(result.returncode, 127)
        self.assertIn(b"ApexAI launcher", result.stderr)

    def test_installs_both_compatibility_commands_preserving_legacy_data(self):
        legacy = self.home / ".spectre"
        legacy.mkdir()
        settings = legacy / "settings.json"
        content = json.dumps({"theme": "personal", "padding": "x" * 6000}).encode()
        settings.write_bytes(content)
        (legacy / "sessions").mkdir()
        (legacy / "sessions" / "keep").write_text("existing session\n")
        result = self._run(self.spectre / "install.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(settings.read_bytes(), content)
        self.assertEqual((legacy / "sessions" / "keep").read_text(), "existing session\n")
        self.assertTrue(os.path.samefile(self.home / ".apexai/bin/apexai", self.apex / "apexai.sh"))
        aliases = [legacy / "bin/spectre", self.home / ".apexai/bin/spectre"]
        for alias in aliases:
            self.assertTrue(alias.is_symlink())
            self.assertTrue(os.path.samefile(alias, self.spectre / "spectre"))
        inodes = [alias.lstat().st_ino for alias in aliases]
        self.assertEqual(self._run(self.spectre / "install.sh").returncode, 0)
        self.assertEqual([alias.lstat().st_ino for alias in aliases], inodes)
        self.assertEqual(settings.read_bytes(), content)
        self.assertTrue((self.home / ".bashrc").read_text().startswith("# preserve personal configuration\n"))
        for alias in aliases:
            self.assertEqual(self._run(alias, "--help").returncode, 0)
            self.assertEqual(json.loads(self.capture.read_text())["argv"], ["--help"])

    def test_preserves_conflicting_personal_spectre_command(self):
        command = self.home / ".spectre/bin/spectre"
        command.parent.mkdir(parents=True)
        command.write_text("personal command\n")
        result = self._run(self.spectre / "install.sh")
        self.assertFalse(command.is_symlink())
        self.assertEqual(command.read_text(), "personal command\n")
        self.assertEqual(result.returncode, 1)

    def test_custom_spectre_home_remains_a_compatibility_location(self):
        legacy = self.home / "custom-spectre"
        self.environment["SPECTRE_HOME"] = str(legacy)
        result = self._run(self.spectre / "install.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(os.path.samefile(legacy / "bin/spectre", self.spectre / "spectre"))
        self.assertTrue((self.home / ".apexai/bin/spectre").exists())
        self.assertTrue(os.path.samefile(self.home / ".apexai/bin/spectre", self.spectre / "spectre"))

    def test_apexai_installer_failure_is_propagated(self):
        (self.apex / "install.sh").write_text("#!/usr/bin/env bash\nexit 23\n")
        result = self._run(self.spectre / "install.sh")
        self.assertEqual(result.returncode, 23)
        self.assertFalse((self.home / ".spectre/bin/spectre").exists())


if __name__ == "__main__":
    unittest.main()
