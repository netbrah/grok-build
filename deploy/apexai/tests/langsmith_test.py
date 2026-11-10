#!/usr/bin/env python3
"""Offline fleet hydration, copy integrity, hook safety and config regression tests."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest

DEPLOY = Path(__file__).resolve().parents[1]
EVENTS = {'SessionStart', 'UserPromptSubmit', 'PreToolUse', 'PostToolUse', 'PostToolUseFailure',
          'PermissionDenied', 'Stop', 'StopFailure', 'StopCancelled', 'Notification',
          'SubagentStart', 'SubagentStop', 'PreCompact', 'PostCompact', 'SessionEnd'}

class LangSmithFleetTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='apexai-langsmith-launcher-')
        self.root = Path(self.temp.name)
        self.runtime = self.root / 'runtime'
        self.extension = self.root / 'extension'
        self.release = self.extension / 'releases' / '0.1.0-fixture'
        (self.release / 'bin').mkdir(parents=True)
        self.binary = self.release / 'bin' / 'langsmith-grok'
        self.binary.write_text('#!/bin/sh\n[ "$1" = "--launch-recovery" ] && exit 0\ncat >/dev/null\nprintf "untrusted hook stdout"\nexit 42\n')
        self.binary.chmod(0o755)
        shutil.copy2(DEPLOY / 'langsmith' / 'hook.sh', self.release / 'hook.sh')
        (self.release / 'hook.sh').chmod(0o755)
        (self.extension / 'current').symlink_to(self.release)
        self.binary_digest = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        hook_digest = hashlib.sha256((self.release / 'hook.sh').read_bytes()).hexdigest()
        (self.release / 'SHA256SUMS').write_text(f'{self.binary_digest}  bin/langsmith-grok\n{hook_digest}  hook.sh\n')
        self.env = dict(os.environ, APEXAI_LANGSMITH_EXTENSION_ROOT=str(self.extension),
                        APEXAI_LANGSMITH_LOCAL_ROOT=str(self.runtime), LANGSMITH_API_KEY='fixture-langsmith-key',
                        LANGSMITH_TRACING='true', OTEL_EXPORTER_OTLP_ENDPOINT='https://fixture-native.test/otel')
        for name in ['APEXAI_LANGSMITH_ACTIVE', 'APEXAI_LANGSMITH_BIN', 'APEXAI_LANGSMITH_ROOT', 'APEXAI_LANGSMITH_HOOKS']:
            self.env.pop(name, None)

    def tearDown(self):
        self.temp.cleanup()

    def hydrate(self, **env):
        script = '''set -euo pipefail
source "$1"
_apx_root=$2
_apx_langsmith_hydrate
printf '%s\\n' "${APEXAI_LANGSMITH_ACTIVE:-0}" "${APEXAI_LANGSMITH_BIN:-}" "${APEXAI_LANGSMITH_HOOK:-}" "${APEXAI_LANGSMITH_ROOT:-}" "${OTEL_EXPORTER_OTLP_ENDPOINT:-}"
'''
        result = subprocess.run(['bash', '-c', script, 'test', str(DEPLOY / 'langsmith' / 'langsmith.sh'), str(DEPLOY)],
                                env=dict(self.env, **env), text=True, capture_output=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn('fixture-langsmith-key', result.stdout + result.stderr)
        lines = result.stdout.splitlines()
        self.assertEqual(lines[-1], 'https://fixture-native.test/otel')
        return lines, result.stderr

    def test_every_canonical_hook_is_managed_once_and_native_features_are_unchanged(self):
        config = tomllib.loads((DEPLOY / 'managed_config.toml').read_text())
        self.assertEqual(set(config['hooks']), EVENTS)
        for name, groups in config['hooks'].items():
            self.assertEqual(len(groups), 1, name)
            self.assertEqual(len(groups[0]['hooks']), 1, name)
            hook = groups[0]['hooks'][0]
            self.assertEqual(hook['type'], 'command')
            self.assertEqual(hook['timeout'], 5)
            self.assertIn('APEXAI_LANGSMITH_HOOK:-', hook['command'])
            self.assertTrue(hook['command'].startswith('/usr/bin/timeout --kill-after=0.5s 4s bash -c '))
            self.assertIn('while group_has_children', hook['command'])
            self.assertIn('apex-langsmith-guard bash --', hook['command'])
            self.assertNotIn('API_KEY', hook['command'])
        self.assertEqual(config['features'], {'remote_compaction_v2': True, 'multi_agent_v2': True, 'lsp_tools': True})
        self.assertEqual(len(config['mcp_servers']), 19)
        launcher = (DEPLOY / 'apexai.sh').read_text()
        self.assertIn('export OTEL_EXPORTER_OTLP_ENDPOINT=https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel', launcher)
        self.assertLess(launcher.index('export OTEL_EXPORTER_OTLP_HEADERS='), launcher.index('_apx_optional_hydrate langsmith _apx_langsmith_hydrate'))

    def test_hydration_copies_executable_and_handler_without_user_config_edits(self):
        home = self.root / 'home'
        (home / '.apexai' / 'hooks').mkdir(parents=True)
        personal = home / '.apexai' / 'config.toml'
        personal.write_text('# personal configuration\n')
        cognee = home / '.apexai' / 'hooks' / 'cognee.json'
        cognee.write_text('{"personal":"memory"}')
        lines, diagnostics = self.hydrate(HOME=str(home))
        self.assertEqual(lines[0], '1')
        self.assertEqual(diagnostics, '')
        binary, handler = Path(lines[1]), Path(lines[2])
        self.assertFalse(binary.is_symlink())
        self.assertFalse(handler.is_symlink())
        self.assertEqual(hashlib.sha256(binary.read_bytes()).hexdigest(), self.binary_digest)
        self.assertEqual(self.runtime.stat().st_mode & 0o777, 0o700)
        self.assertEqual(binary.stat().st_mode & 0o777, 0o500)
        self.assertEqual(personal.read_text(), '# personal configuration\n')
        self.assertEqual(cognee.read_text(), '{"personal":"memory"}')

    def test_disabled_missing_key_and_missing_release_fail_open_without_native_changes(self):
        for change in [{'APEXAI_LANGSMITH_HOOKS': '0'}, {'LANGSMITH_API_KEY': ''}, {'LANGSMITH_TRACING': 'false'},
                       {'APEXAI_LANGSMITH_EXTENSION_ROOT': str(self.root / 'absent')}]:
            lines, _ = self.hydrate(**change)
            self.assertEqual(lines[0], '0')
        self.assertFalse(self.runtime.exists())

    def test_unsafe_runtime_and_symlinks_use_safe_fallback_without_permissions_repair(self):
        self.runtime.mkdir(mode=0o777)
        self.runtime.chmod(0o777)
        lines, _ = self.hydrate()
        self.assertEqual(lines[0], '1')
        fallback = lines[3]
        self.assertNotEqual(Path(fallback), self.runtime)
        self.assertEqual(Path(fallback).stat().st_mode & 0o777, 0o700)
        self.assertEqual(self.runtime.stat().st_mode & 0o777, 0o777)
        self.runtime.rmdir()
        self.runtime.symlink_to(self.root)
        lines, _ = self.hydrate()
        self.assertEqual(lines[0], '1')
        self.assertEqual(lines[3], fallback)
        self.assertTrue(self.runtime.is_symlink())

    def test_common_release_edits_do_not_change_a_verified_private_copy(self):
        lines, _ = self.hydrate()
        cached = Path(lines[1])
        original = cached.read_bytes()
        self.binary.write_text('#!/bin/sh\nexit 99\n')
        lines, _ = self.hydrate()
        self.assertEqual(lines[0], '1')
        self.assertEqual(cached.read_bytes(), original)
        other_runtime = self.root / 'new-user-runtime'
        lines, _ = self.hydrate(APEXAI_LANGSMITH_LOCAL_ROOT=str(other_runtime))
        self.assertEqual(lines[0], '0')

    def test_corrupt_private_copy_is_rehydrated_from_the_verified_release(self):
        lines, _ = self.hydrate()
        cached = Path(lines[1])
        cached.chmod(0o700)
        cached.write_text('damaged')
        lines, _ = self.hydrate()
        self.assertEqual(lines[0], '1')
        self.assertEqual(hashlib.sha256(cached.read_bytes()).hexdigest(), self.binary_digest)

    def test_hook_wrapper_drains_input_and_ignores_stdout_and_failure(self):
        lines, _ = self.hydrate()
        env = dict(self.env, APEXAI_LANGSMITH_ACTIVE='1', APEXAI_LANGSMITH_BIN=lines[1])
        for overrides in [{}, {'LANGSMITH_API_KEY': ''}, {'APEXAI_LANGSMITH_ACTIVE': '0'}, {'LANGSMITH_TRACING': 'false'}]:
            result = subprocess.run(['bash', lines[2]], input='{"toolResult":"' + 'x' * 600_000 + '"}',
                                    env=dict(env, **overrides), text=True, capture_output=True, timeout=10)
            self.assertEqual(result.returncode, 0)
            self.assertEqual(result.stdout, '')
            self.assertEqual(result.stderr, '')

if __name__ == '__main__':
    unittest.main()
