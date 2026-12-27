"""Offline checks for route credentials at the child and evidence boundaries."""
import contextlib
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from . import run
else:
    import run


class CaseCredentialsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.live = self.root / "live"
        self.live.mkdir()
        (self.live / "proxy-auth-stub.sh").write_text("#!/bin/sh\nexit 0\n")
        (self.live / "config.toml").write_text("""
models_base_url = "http://127.0.0.1:9/v1"
[model.first]
env_key = "FIRST_CUSTOM"
[model.second]
env_key = "SECOND_CUSTOM"
[model.second.env_http_headers]
"x-api-key" = "HEADER_CUSTOM"
""")
        self.cases = self.root / "cases"
        self.cases.mkdir()
        self.child = self.root / "child"
        self.child.write_text("""#!/bin/sh
test -n "$FIRST_CUSTOM" && test -z "$SECOND_CUSTOM$HEADER_CUSTOM$CODEX_LLM_PROXY_KEY" || exit 7
printf '{"type":"text","data":"echo %s"}\\n' "$FIRST_CUSTOM"
printf '%s' "$FIRST_CUSTOM" >&2
""")
        self.child.chmod(0o700)
        self.env = {"FIRST_CUSTOM": "violet umbrella",
                    "SECOND_CUSTOM": "green suitcase",
                    "HEADER_CUSTOM": "Basic purple notebook",
                    "CODEX_LLM_PROXY_KEY": "blue umbrella",
                    "GROK_DIRECT_PLACEHOLDER_KEY": "excluded marker"}
        self.case = {"id": "FIRST", "model": "first",
                     "steps": [{"op": "turn", "prompt": "echo"}],
                     "assert": {"exit": 0}}

    def run_local(self, out, *flags):
        (self.cases / "case.json").write_text(json.dumps(self.case))
        log = io.StringIO()
        with (patch.dict(os.environ, {"PATH": os.environ["PATH"], **self.env}, clear=True),
              patch.object(run, "CASES_DIR", str(self.cases)),
              contextlib.redirect_stdout(log), contextlib.redirect_stderr(log)):
            code = run.main(["--live-home", str(self.live), "--bin", str(self.child),
                             "--out", str(out), *flags])
        return code, log.getvalue()

    def test_child_only_receives_selected_key_with_or_without_capture(self):
        for flags in (["--no-wirecap"], []):
            with self.subTest(flags=flags):
                out = self.root / ("direct" if flags else "captured")
                code, log = self.run_local(out, *flags)
                report = json.loads((out / "report.json").read_text())
                self.assertEqual(report["rows"][0]["turns"][0]["exit"], 0)
                self.assertEqual(code, 0, log)
                self.assertEqual((out / "first/wire").exists(), not flags)

    def test_invalid_toml_fails_without_printing_config(self):
        (self.live / "config.toml").write_text('base_url = "private-value')
        code, log = self.run_local(self.root / "invalid")
        self.assertEqual(code, 2)
        self.assertNotIn("private-value", log)

    def test_ambiguous_credentials_block_before_launch(self):
        with (self.live / "config.toml").open("a") as config:
            config.write('authorization = "ANOTHER_HEADER"\n')
        out = self.root / "ambiguous"
        code, log = self.run_local(out, "--no-wirecap")
        self.assertEqual(code, 1)
        row = json.loads((out / "report.json").read_text())["rows"][0]
        self.assertEqual(row["status"], "BLOCKED")
        self.assertEqual(row["turns"], [])
        self.assertNotIn("ANOTHER_HEADER", log)

    def test_raw_output_and_reports_mask_echoed_key(self):
        out = self.root / "captured"
        code, log = self.run_local(out)
        for name in ("first/wire/stdout.ndjson.0", "report.md", "report.json"):
            with self.subTest(file=name):
                text = (out / name).read_text()
                self.assertNotIn(self.env["FIRST_CUSTOM"], text)
                self.assertIn("echo ***REDACTED***", text)
        self.assertNotIn(self.env["FIRST_CUSTOM"], log)
        self.assertEqual(code, 0, log)

    def test_header_route_sweeps_the_overridden_env_key_too(self):
        self.case["model"] = "second"
        self.child.write_text("""#!/bin/sh
test -n "$HEADER_CUSTOM" && test -z "$SECOND_CUSTOM$FIRST_CUSTOM" || exit 7
echo '{"type":"text","data":"green suitcase and purple notebook"}'
""")
        out = self.root / "header"
        code, log = self.run_local(out)
        for name in ("first/wire/stdout.ndjson.0", "report.md", "report.json"):
            text = (out / name).read_text()
            self.assertIn("***REDACTED*** and ***REDACTED***", text)
        self.assertEqual(code, 0, log)

    def test_acp_log_masks_a_split_header_and_partial_line(self):
        path = self.root / "acp.log"
        with patch.dict(os.environ, self.env):
            session = run.AcpSession("", "", "", "second", path,
                                     credential_names=["HEADER_CUSTOM"],
                                     sweep_names=["HEADER_CUSTOM", "SECOND_CUSTOM"])
            session.log.write("purple note")
            session.log.write("book\ngreen suitcase")
            session.log.close()
        self.assertEqual(path.read_text(), "***REDACTED***\n***REDACTED***")

    def test_sweeps_cover_both_rungs_and_exclude_placeholder(self):
        out = self.root / "direct"
        out.mkdir()
        self.case["config_patch"] = {"model/first/env_key": "PATCHED_CUSTOM"}
        self.env["PATCHED_CUSTOM"] = self.env.pop("FIRST_CUSTOM")
        self.child.write_text("#!/bin/sh\nexit 0\n")
        (out / "other.log").write_text("violet umbrella\ngreen suitcase\npurple notebook\nexcluded marker")
        code, log = self.run_local(out, "--no-wirecap")
        self.assertEqual(code, 1)
        report = json.loads((out / "report.json").read_text())
        self.assertEqual(report["redaction_hits"], 3)
        verdict = json.loads((out / "run-verdict.json").read_text())
        self.assertEqual(verdict["sweep_hits"], report["redaction_hits"] + 1)
        for value in ("violet umbrella", "green suitcase", "purple notebook"):
            self.assertNotIn(value, log + (out / "report.md").read_text())


if __name__ == "__main__":
    unittest.main()
