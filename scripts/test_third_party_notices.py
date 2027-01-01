"""Exercise the notices CLI with a small, offline Cargo metadata fixture."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parent
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
GIT = "git+https://example.org/zeta#01234567"


class NoticesTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.script = self.root / "scripts" / "generate_third_party_notices.py"
        self.data = self.script.parent / "notices"
        self.data.mkdir(parents=True)
        shutil.copyfile(SCRIPTS / self.script.name, self.script)
        (self.root / "LICENSE").write_text("Shared Apache text\n")
        (self.data / "MIT.txt").write_text("Shared MIT text\n")
        (self.data / "additional.txt").write_text("Bundled theme credits\n")
        self.overrides = self.data / "overrides.toml"
        self.overrides.write_text("[missing]\n")
        self.notices = self.root / "THIRD-PARTY-NOTICES"
        self.packages = []
        self.add_package("zeta", "1.0.0", GIT)
        self.add_package("alpha", "2.0.0+build", REGISTRY)
        self.add_package("alpha", "1.0.0", REGISTRY)
        self.add_package("local", "1.0.0", None)
        self.write_lock()

        cargo = self.root / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            'test "$1" = metadata || exit 3\n'
            'for flag in --offline --locked --all-features "--format-version 1"; do\n'
            '  case " $* " in *" $flag "*) ;; *) exit 4 ;; esac\n'
            'done\n'
            'cat metadata.json\n'
        )
        cargo.chmod(0o755)

    def add_package(self, name, version, source):
        directory = self.root / f"{name}-{version}"
        directory.mkdir()
        (directory / "LICENSE-MIT").write_bytes(b"Copyright 2025 Example\r\nExact text. \r\n")
        self.packages.append({
            "name": name,
            "version": version,
            "source": source,
            "authors": ["Example"],
            "license": "MIT",
            "license_file": None,
            "repository": f"https://example.org/{name}",
            "homepage": None,
            "manifest_path": str(directory / "Cargo.toml"),
        })

    def write_lock(self):
        with (self.root / "Cargo.lock").open("w") as lock:
            for package in self.packages:
                print("[[package]]", file=lock)
                for field in ("name", "version", "source"):
                    if package[field]:
                        print(f'{field} = "{package[field]}"', file=lock)

    def cli(self, mode, expected=0):
        (self.root / "metadata.json").write_text(json.dumps({"packages": self.packages}))
        result = subprocess.run(
            [sys.executable, self.script, mode],
            cwd=self.data, capture_output=True, text=True,
            env={**os.environ, "PATH": str(self.root) + os.pathsep + os.environ["PATH"]},
        )
        self.assertEqual(result.returncode, expected, result.stderr)
        return result.stderr

    def test_sorted_exact_shared_texts_and_check(self):
        zeta = self.root / "zeta-1.0.0"
        (zeta / "NOTICE").write_text("Retain this notice.\n")
        (zeta / "native").mkdir()
        (zeta / "native/COPYING").write_text("Native linking exception.\n")
        self.cli("--write")
        initial = self.notices.read_bytes()
        self.assertLess(initial.index(b"alpha 1.0.0"), initial.index(b"alpha 2.0.0+build"))
        self.assertLess(initial.index(b"alpha 2.0.0+build"), initial.index(b"zeta 1.0.0"))
        self.assertNotIn(b"local 1.0.0", initial)
        self.assertIn(GIT.encode(), initial)
        self.assertIn(b"Source:  https://example.org/alpha", initial)
        self.assertIn(b"License: MIT", initial)
        self.assertIn(b"Bundled theme credits", initial)
        part_two = initial.split("PART II — LICENSE TEXTS".encode())[1]
        self.assertEqual(part_two.count(b"Copyright 2025 Example\r\nExact text. \r\n"), 1)
        self.assertIn(b"Retain this notice.\n", part_two)
        self.assertIn(b"Native linking exception.\n", part_two)
        self.packages.reverse()
        self.write_lock()
        self.cli("--write")
        self.assertEqual(self.notices.read_bytes(), initial)
        self.cli("--check")

    def test_missing_crate(self):
        self.cli("--write")
        self.add_package("added", "1.0.0", REGISTRY)
        self.write_lock()
        self.assertIn("missing: added 1.0.0", self.cli("--check", 1))

    def test_stale_crate(self):
        self.cli("--write")
        self.packages.pop(0)
        self.write_lock()
        self.assertIn("stale: zeta 1.0.0", self.cli("--check", 1))

    def test_byte_drift_and_absent_output_are_not_rewritten(self):
        self.cli("--check", 1)
        self.assertFalse(self.notices.exists())
        self.cli("--write")
        edited = self.notices.read_bytes().replace(b"\r\n", b"\n")
        self.notices.write_bytes(edited)
        self.assertIn("first difference", self.cli("--check", 1))
        self.assertEqual(self.notices.read_bytes(), edited)

    def test_wrong_metadata_source_cannot_replace_a_locked_package(self):
        self.packages[0]["source"] = REGISTRY
        self.assertIn("Cargo.lock", self.cli("--write", 2))
        self.assertFalse(self.notices.exists())

    def test_missing_metadata_is_not_silently_skipped(self):
        self.packages.pop(0)
        self.assertIn("zeta", self.cli("--write", 2))
        self.assertFalse(self.notices.exists())

    def test_source_header_and_dual_license_supplement(self):
        zeta = self.root / "zeta-1.0.0"
        (zeta / "LICENSE-MIT").unlink()
        (zeta / "COPYING").write_text("See the upstream license.\n")
        (zeta / "lib.rs").write_text(
            "// Copyright 2025 Contributors (Example Project,\n"
            "// on behalf of its members)\n"
            "\tCOPYRIGHT 605\n"
        )
        self.packages[0]["license"] = "Apache-2.0/MIT"
        self.overrides.write_text(
            '[missing]\n[supplement]\n'
            '"zeta 1.0.0" = { license = "MIT", reason = "COPYING is a pointer." }\n'
        )
        self.cli("--write")
        part_one = self.notices.read_text().split("PART II — LICENSE TEXTS")[0]
        self.assertIn("License: MIT  (upstream declares: Apache-2.0/MIT)", part_one)
        self.assertIn("Copyright 2025 Contributors (Example Project, on behalf of its members)", part_one)
        self.assertNotIn("COPYRIGHT 605", part_one)
        self.assertIn("COPYING is a pointer.", part_one)

    def test_missing_license_requires_versioned_approval(self):
        (self.root / "zeta-1.0.0/LICENSE-MIT").unlink()
        self.assertIn("zeta 1.0.0", self.cli("--write", 2))
        self.overrides.write_text('[missing]\n"zeta 1.0.0" = "MIT"\n')
        self.cli("--write")
        self.assertIn("No packaged license file", self.notices.read_text())
        self.assertIn("Shared MIT text", self.notices.read_text())
        (self.root / "zeta-1.0.0/LICENCE").write_text("New actual license")
        self.assertIn("zeta 1.0.0", self.cli("--check", 2))

    def test_manifest_file_and_compound_license(self):
        zeta = self.root / "zeta-1.0.0"
        (zeta / "LICENSE-MIT").unlink()
        (zeta / "terms.txt").write_text("Both licenses.\n")
        self.packages[0].update(license="MIT AND ISC", license_file="terms.txt")
        self.cli("--write")
        text = self.notices.read_text()
        self.assertIn("License: MIT AND ISC", text)
        self.assertIn("Both licenses.", text)


if __name__ == "__main__":
    unittest.main()
