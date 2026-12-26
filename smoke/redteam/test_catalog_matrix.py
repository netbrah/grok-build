"""Offline catalog matrix CLI tests."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


class CatalogMatrixTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        here = Path(__file__).resolve().parent
        for source in (here / "catalog_matrix.py", here / "run.py", here.parent / "wiretap" / "wiretap.py"):
            dest = root / source.parent.name / source.name
            dest.parent.mkdir(exist_ok=True)
            shutil.copyfile(source, dest)

        binary = root / "binary"
        binary.write_bytes(b"non-executable fixture")
        profiles = root / "profiles.json"
        projection = root / "projection.json"
        row = {"base_url": "https://example.invalid", "model": "demo", "api_backend": "responses"}
        projection.write_text(json.dumps({"model_profiles": {"demo": row}}))
        profiles.write_text(json.dumps({"profiles": [{
            "provider": "local", "profile_id": "demo", "catalog_id": "demo", "config_slug": "demo",
            "base_url": row["base_url"], "api_backend": row["api_backend"], "wire_model_id": row["model"],
            "credential_env": "OFFLINE_KEY", "modality": {"classification": "conversational"},
            "control_profile": {"store": False},
        }]}))

        self.out = root / "plan"
        self.driver = root / "redteam" / "catalog_matrix.py"
        self.capture = self.driver.with_name("provider_capture.py")
        self.inputs = ["--binary", binary, "--binary-sha256", hashlib.sha256(binary.read_bytes()).hexdigest(),
                       "--profiles", profiles, "--config-projection", projection]

    def cli(self, command, *args):
        return subprocess.run([sys.executable, "-B", self.driver, command, "--out", self.out, *args],
                              env={}, text=True, capture_output=True, timeout=10)

    def plan(self):
        result = self.cli("plan", *self.inputs)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        plan = json.loads((self.out / "plan.json").read_text())
        self.assertEqual(json.loads(result.stdout)["plan_hash"], plan["plan_hash"])
        for pin in plan["pins"].values():
            self.assertEqual(hashlib.sha256(Path(pin["path"]).read_bytes()).hexdigest(), pin["sha256"])
        return plan

    def test_plan_without_capture_pins_inputs_and_refuses_live_work(self):
        plan = self.plan()
        self.assertEqual(set(plan["pins"]), {"driver", "runner", "wiretap", "profiles",
                                             "binary", "python", "config_projection"})
        state = (self.out / "state.json").read_bytes()
        self.capture.write_text("raise AssertionError('unpinned capture')")
        for mode in ("run", "repeat"):
            with self.subTest(mode=mode):
                result = self.cli(mode, "--live", "--case-id", plan["cases"][0]["case_id"],
                                  "--max-cases", "1", "--max-posts", "12")
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertEqual(json.loads(result.stdout), {"error": "provider_capture_not_pinned"})
                self.assertEqual((self.out / "state.json").read_bytes(), state)

    def test_missing_pinned_capture_rejects_resume(self):
        self.capture.write_text("raise AssertionError('plan must not import capture')")
        plan = self.plan()
        self.assertEqual(Path(plan["pins"]["capture"]["path"]), self.capture)
        self.capture.rename(self.capture.with_suffix(".disabled"))
        result = self.cli("run", "--live", "--select", "native", "--max-cases", "1", "--max-posts", "12")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertEqual(json.loads(result.stdout), {"error": "resume_pin_mismatch"})


if __name__ == "__main__":
    unittest.main()
