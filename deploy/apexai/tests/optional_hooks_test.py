#!/usr/bin/env python3
"""Exercise optional startup and the actual managed telemetry commands."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import tomllib
import unittest

DEPLOY = Path(__file__).resolve().parents[1]


class OptionalStartupTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='apexai-optional-startup-')
        self.root = Path(self.temp.name)
        self.deployment = self.root / 'deployment'
        self.shared = self.root / 'shared'
        self.home = self.root / 'home'
        for directory in [self.deployment / 'bin', self.deployment / 'langsmith',
                          self.shared / 'opsec/bin', self.home]:
            directory.mkdir(parents=True)
        for name in ['apexai.sh', 'home-compat.sh', 'managed_config.toml']:
            shutil.copy2(DEPLOY / name, self.deployment / name)
        self.launcher = self.deployment / 'apexai.sh'
        self.launcher.chmod(0o755)
        (self.shared / 'opsec/bin/.apex-mcp-env.dat').write_text('fixture')
        (self.shared / 'apex').write_text('''
_opsec_mcp_env_decode() {
    printf '%s\\n' 'export LANGSMITH_API_KEY=fixture-tracing-key'
}
return 0
''')
        native = self.deployment / 'bin/apexai'
        native.write_text('''#!/usr/bin/env bash
printf '%s\\0' native-entry "${APEXAI_LANGSMITH_ACTIVE:-0}" \\
    "${APEXAI_LANGSMITH_BIN:-}" "${APEXAI_LANGSMITH_HOOK:-}" \\
    "${APEXAI_LANGSMITH_ROOT:-}" "${APEX_LLM_PROXY_KEY:-}" \\
    "${OTEL_EXPORTER_OTLP_ENDPOINT:-}" "${APEXAI_COGNEE_ACTIVE:-0}"
''')
        native.chmod(0o755)
        self.library = self.deployment / 'langsmith/langsmith.sh'
        self.env = dict(os.environ, HOME=str(self.home), APEXAI_SHARED_APEX_ROOT=str(self.shared),
                        APEX_LLM_PROXY_KEY='fixture-model-key', APEXAI_SKIP_KEY_VALIDATE='1',
                        APEXAI_COGNEE='0', APEXAI_LANGSMITH_ACTIVE='1',
                        APEXAI_LANGSMITH_BIN='/inherited/binary', APEXAI_LANGSMITH_ROOT='/inherited/root',
                        APEXAI_LANGSMITH_HOOK='/inherited/hook', APEXAI_COGNEE_ACTIVE='1')

    def tearDown(self):
        self.temp.cleanup()

    def launch(self, source=None, interpreter=None):
        if source is not None:
            self.library.write_text(source)
        started = time.monotonic()
        command = [str(self.launcher)]
        if interpreter is not None:
            command.insert(0, interpreter)
        result = subprocess.run(command, env=self.env, capture_output=True, text=True, timeout=15)
        elapsed = time.monotonic() - started
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, '')
        self.assertTrue(result.stdout.endswith('\0'), result.stdout)
        lines = result.stdout.split('\0')[:-1]
        self.assertEqual(len(lines), 8, result.stdout)
        self.assertEqual(lines[0], 'native-entry')
        self.assertEqual(lines[5], 'fixture-model-key')
        self.assertEqual(lines[6], 'https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel')
        self.assertEqual(lines[7], '0')
        return lines, elapsed

    def assert_inert(self, lines):
        self.assertEqual(lines[1], '0')
        self.assertEqual(lines[2], '')
        self.assertEqual(lines[3], str(self.deployment / 'langsmith/hook.sh'))
        self.assertEqual(lines[4], '')

    def test_absent_bootstrap_clears_inherited_activation(self):
        lines, _ = self.launch()
        self.assert_inert(lines)

    def test_malformed_exiting_or_missing_function_bootstrap_cannot_abort_native(self):
        for source in ['invalid syntax )', 'exit 73', '# no function\n',
                       '_apx_langsmith_hydrate() { export APEXAI_LANGSMITH_ACTIVE=1; exit 0; }',
                       '_apx_langsmith_hydrate() { export APEXAI_LANGSMITH_ACTIVE=1; return 47; }']:
            with self.subTest(source=source):
                lines, _ = self.launch(source)
                self.assert_inert(lines)

    def test_handoff_is_literal_complete_and_allowlisted(self):
        marker = self.root / 'must-not-be-executed'
        literal = '$(touch ' + str(marker) + ')'
        source = '''_apx_langsmith_hydrate() {
    printf 'untrusted stdout'
    printf 'fixture-tracing-key' >&2
    export APEXAI_LANGSMITH_ACTIVE=1
    export APEXAI_LANGSMITH_BIN='{literal}'
    export APEXAI_LANGSMITH_HOOK=/fixture/hook
    export APEXAI_LANGSMITH_ROOT=/fixture/runtime
    export APEX_LLM_PROXY_KEY=must-not-be-imported
    export OTEL_EXPORTER_OTLP_ENDPOINT=https://must-not-be-imported.test
}
'''.replace('{literal}', literal)
        lines, _ = self.launch(source)
        self.assertEqual(lines[1:5], ['1', literal, '/fixture/hook', '/fixture/runtime'])
        self.assertFalse(marker.exists())

    def test_legacy_bash_preserves_bootstrap_exports_and_literals(self):
        legacy_bash = os.environ.get('APEXAI_TEST_BASH42', '/usr/software/bin/bash')
        if not Path(legacy_bash).is_file():
            self.skipTest('Bash 4.2 is unavailable; set APEXAI_TEST_BASH42')
        version = subprocess.run([legacy_bash, '--version'], capture_output=True,
                                 text=True, env={'PATH': '/usr/bin:/bin', 'LC_ALL': 'C'})
        if version.returncode or 'version 4.2.' not in version.stdout:
            self.skipTest('APEXAI_TEST_BASH42 must select Bash 4.2')
        self.env.pop('BASH_ENV', None)
        self.env['LC_ALL'] = 'C'
        marker = self.root / 'must-not-be-executed'
        literal = '$(touch ' + str(marker) + ')\nwhite space\n\n'
        source = '''_apx_langsmith_hydrate() {
    export APEXAI_LANGSMITH_ACTIVE=1
    export APEXAI_LANGSMITH_BIN='{literal}'
    export APEXAI_LANGSMITH_HOOK=/fixture/hook
    export APEXAI_LANGSMITH_ROOT=/fixture/runtime
    export APEX_LLM_PROXY_KEY=must-not-be-imported
}
'''.replace('{literal}', literal)
        for interpreter in ['/bin/bash', legacy_bash]:
            with self.subTest(interpreter=interpreter):
                self.env['PATH'] = str(Path(interpreter).parent) + ':/usr/bin:/bin'
                lines, _ = self.launch(source, interpreter=interpreter)
                self.assertEqual(lines[1:5], ['1', literal, '/fixture/hook', '/fixture/runtime'])
                self.assertFalse(marker.exists())

    def test_handoff_rejects_incomplete_extra_or_reordered_fields(self):
        self.library.write_text('# fixture bootstrap\n')
        shims = self.root / 'shims'
        shims.mkdir()
        timeout = shims / 'timeout'
        timeout.write_text('#!/bin/sh\nexec /bin/cat "$APEXAI_TEST_FRAME"\n')
        timeout.chmod(0o755)
        frame_path = self.root / 'frame'
        self.env.update(PATH=str(shims) + ':' + self.env['PATH'],
                        APEXAI_TEST_FRAME=str(frame_path))
        fields = ['apexai-bootstrap-v1', 'APEXAI_LANGSMITH_ACTIVE', '1',
                  'APEXAI_LANGSMITH_BIN', '/fixture/binary',
                  'APEXAI_LANGSMITH_HOOK', '/fixture/hook',
                  'APEXAI_LANGSMITH_ROOT', '/fixture/runtime', 'complete']
        complete = ('\0'.join(fields) + '\0').encode()
        frames = {
            'missing-final-delimiter': complete[:-1],
            'unterminated-extra-field': complete + b'extra',
            'extra-field': complete + b'extra\0',
            'partial-frame': ('\0'.join(fields[:3]) + '\0').encode(),
            'reordered-name': complete.replace(b'APEXAI_LANGSMITH_BIN', b'APEXAI_LANGSMITH_ROOT', 1),
        }
        for name, frame in frames.items():
            with self.subTest(frame=name):
                frame_path.write_bytes(frame)
                lines, _ = self.launch()
                self.assert_inert(lines)

    def test_hanging_bootstrap_is_killed_before_native_entry(self):
        lines, elapsed = self.launch('_apx_langsmith_hydrate() { trap "" TERM; sleep 60; }')
        self.assert_inert(lines)
        self.assertLess(elapsed, 12.5)

    def test_exec_in_bootstrap_is_bounded_and_cannot_replace_native(self):
        lines, elapsed = self.launch('exec sleep 60')
        self.assert_inert(lines)
        self.assertLess(elapsed, 12.5)


class ManagedTelemetryCommandTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='apexai-managed-hook-')
        self.root = Path(self.temp.name)
        self.handler = self.root / 'hook.sh'
        self.marker = self.root / 'executed'
        config = tomllib.loads((DEPLOY / 'managed_config.toml').read_text())
        self.commands = [hook['command'] for groups in config['hooks'].values()
                         for group in groups for hook in group['hooks']]
        self.assertEqual(len(self.commands), 15)
        self.assertEqual(len(set(self.commands)), 1)
        self.env = dict(os.environ, APEXAI_LANGSMITH_HOOK=str(self.handler),
                        APEXAI_TEST_MARKER=str(self.marker))

    def tearDown(self):
        self.temp.cleanup()

    def run_command(self, source=None, mode=0o500, command=None):
        if source is not None:
            self.handler.write_text(source)
            self.handler.chmod(mode)
        started = time.monotonic()
        result = subprocess.run(['/bin/sh', '-c', command or self.commands[0]],
                                env=self.env, input='{"payload":"' + 'x' * 600_000 + '"}',
                                text=True, capture_output=True, timeout=6)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, '')
        self.assertEqual(result.stderr, '')
        return time.monotonic() - started

    def test_all_fifteen_commands_suppress_decision_output_and_nonzero_status(self):
        self.handler.write_text('printf \'{"decision":"block"}\'; printf "untrusted stderr" >&2; exit 42\n')
        for command in self.commands:
            with self.subTest(command=command):
                self.run_command(command=command)

    def test_handler_without_execute_permission_still_runs_safely(self):
        self.run_command(': > "$APEXAI_TEST_MARKER"; exit 47\n', mode=0o400)
        self.assertTrue(self.marker.exists())

    def test_missing_unreadable_or_directory_handler_is_inert(self):
        self.run_command()
        self.run_command('exit 99\n', mode=0)
        self.handler.chmod(0o600)
        self.handler.unlink()
        self.handler.mkdir()
        self.run_command()

    def test_killed_handler_cannot_change_command_status_or_break_large_input(self):
        self.run_command('kill -KILL $$\n')

    def test_handler_ignoring_term_is_killed_inside_native_deadline(self):
        elapsed = self.run_command('trap "" TERM; sleep 60; : > "$APEXAI_TEST_MARKER"\n')
        self.assertLess(elapsed, 4.8)
        self.assertFalse(self.marker.exists())


if __name__ == '__main__':
    unittest.main()
