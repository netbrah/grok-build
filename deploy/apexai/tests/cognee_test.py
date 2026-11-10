#!/usr/bin/env python3
"""Offline passive Cognee hydration, writer safety and injection regressions."""
import asyncio
import contextlib
import fcntl
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import types
import unittest
from unittest.mock import MagicMock, patch

DEPLOY = Path(__file__).resolve().parents[1]
COGNEE = DEPLOY / 'cognee'
SUPERVISOR = COGNEE / 'ops' / 'ensure-managed-server.py'
FIXTURE_KEY = 'offline-fixture-key-not-a-real-credential-0123456789'


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class CogneeFleetTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='apexai-cognee-test-', dir='/var/tmp')
        self.root = Path(self.temp.name)
        self.runtime = self.root / 'runtime'
        self.extension = self.root / 'extension'
        self.release = self.extension / 'releases' / 'fixture-package'
        (self.release / 'bin').mkdir(parents=True)
        (self.release / 'scripts').mkdir()
        binary = self.release / 'bin' / 'cognee-http-server'
        binary.write_text('#!/bin/sh\nexit 0\n')
        binary.chmod(0o755)
        digest = hashlib.sha256(binary.read_bytes()).hexdigest()
        (self.release / 'bin' / 'SHA256SUMS').write_text(f'{digest}  cognee-http-server\n')
        (self.extension / 'current').symlink_to(self.release)
        self.helper = self.release / 'scripts' / 'ensure-managed-server.py'
        self.helper.write_text('''import argparse, os, time
from pathlib import Path
p = argparse.ArgumentParser()
p.add_argument('--binary')
p.add_argument('--runtime-dir')
p.add_argument('--expected-sha256')
p.add_argument('--timeout', type=float, default=90)
a = p.parse_args()
if os.environ.get('FIXTURE_BLOCK') == '1':
    time.sleep(60)
r = Path(a.runtime_dir)
r.mkdir(mode=0o700, parents=True, exist_ok=True)
k = r / 'http-api.key'
k.write_text('offline-fixture-key-not-a-real-credential-0123456789\\n')
k.chmod(0o600)
print(os.environ.get('FIXTURE_URL', 'http://127.0.0.1:41000'))
''')
        home = self.root / 'home'
        home.mkdir()
        self.env = dict(os.environ, HOME=str(home), GROK_HOME=str(home / '.apexai'),
                        APEX_COGNEE_EXTENSION_ROOT=str(self.extension),
                        APEX_COGNEE_LOCAL_ROOT=str(self.runtime), APEX_LLM_PROXY_KEY=FIXTURE_KEY)
        for name in ['APEXAI_COGNEE_ACTIVE', 'APEXAI_COGNEE_RELEASE_DIR', 'APEX_COGNEE_RELEASE']:
            self.env.pop(name, None)

    def tearDown(self):
        self.temp.cleanup()

    def hydrate(self, **env):
        script = '''set -euo pipefail
source "$1"
_apx_root=$2
_apx_cognee_hydrate
python3 - "$2" <<'PY'
import json, os, sys
print(json.dumps({'active': os.environ.get('APEXAI_COGNEE_ACTIVE') == '1',
                  'local': os.environ.get('COGNEE_BASE_URL') == 'http://127.0.0.1:41000',
                  'key_present': bool(os.environ.get('COGNEE_API_KEY')),
                  'hook_current': os.environ.get('APEXAI_COGNEE_HOOK') == os.path.join(sys.argv[1], 'cognee', 'grok-hook.py')}))
PY
'''
        result = subprocess.run(['bash', '-c', script, 'test', str(COGNEE / 'cognee.sh'), str(DEPLOY)],
                                env=dict(self.env, **env), text=True, capture_output=True, timeout=15)
        self.assertEqual(result.returncode, 0)
        self.assertNotIn(FIXTURE_KEY, result.stdout + result.stderr)
        return json.loads(result.stdout), result.stderr

    def test_passive_hydration_keeps_hooks_without_managed_memory_profile_link(self):
        status, diagnostics = self.hydrate()
        self.assertEqual(status, {'active': True, 'local': True, 'key_present': True, 'hook_current': True})
        self.assertEqual(diagnostics, '')
        home = Path(self.env['HOME'])
        self.assertTrue((home / '.apexai/hooks/cognee.json').exists())
        self.assertFalse((home / '.apex/extensions/cognee').exists())
        self.assertFalse((home / '.apexai/skills/remember-recall').exists())

    def test_parsed_hook_commands_use_quoted_staged_adapter_path(self):
        adapter = self.root / 'staged adapter.py'
        adapter.write_text('import json, sys\nprint(json.dumps({"staged": True, "argument": sys.argv[1]}))\n')
        hooks = json.loads((COGNEE / 'hooks.json').read_text())['hooks']
        for groups in hooks.values():
            for group in groups:
                for hook in group['hooks']:
                    result = subprocess.run(['bash', '-c', hook['command']], input='{}', text=True,
                                            capture_output=True, timeout=3,
                                            env=dict(self.env, APEXAI_COGNEE_HOOK=str(adapter)))
                    self.assertEqual(result.returncode, 0)
                    self.assertTrue(json.loads(result.stdout)['staged'])

    def test_disabled_and_failed_launch_clear_inherited_activation(self):
        for change in [{'APEXAI_COGNEE': '0'}, {'APEX_COGNEE_EXTENSION_ROOT': str(self.root / 'absent')}]:
            status, _ = self.hydrate(APEXAI_COGNEE_ACTIVE='1', APEXAI_COGNEE_HOOK=str(COGNEE / 'grok-hook.py'),
                                     COGNEE_API_KEY=FIXTURE_KEY, **change)
            self.assertFalse(status['active'])
            self.assertFalse(status['key_present'])
            self.assertFalse(status['hook_current'])

    def test_runtime_symlink_is_rejected_without_chmod_or_creation_at_target(self):
        target = self.root / 'personal'
        target.mkdir(mode=0o755)
        target.chmod(0o755)
        self.runtime.symlink_to(target)
        status, _ = self.hydrate()
        self.assertFalse(status['active'])
        self.assertEqual(target.stat().st_mode & 0o777, 0o755)
        self.assertFalse((target / 'http-api.key').exists())

    def test_invalid_endpoint_cannot_enable_memory(self):
        for url in ['https://remote.invalid:443', 'http://127.0.0.1:70000', 'http://127.0.0.1:0',
                    'http://127.0.0.1:41000\n' + FIXTURE_KEY]:
            status, _ = self.hydrate(FIXTURE_URL=url)
            self.assertFalse(status['active'])
            self.assertFalse(status['key_present'])

    def test_supervisor_invocation_has_outer_and_inner_deadlines(self):
        source = (COGNEE / 'cognee.sh').read_text()
        self.assertIn('--kill-after=', source)
        self.assertIn('--timeout', source)
        started = time.monotonic()
        status, _ = self.hydrate(FIXTURE_BLOCK='1')
        self.assertFalse(status['active'])
        self.assertLess(time.monotonic() - started, 12)


class CogneeSupervisorTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='apexai-cognee-supervisor-', dir='/var/tmp')
        self.root = Path(self.temp.name)
        self.runtime = self.root / 'runtime'
        self.runtime.mkdir(mode=0o700)
        self.module = load_module('offline_cognee_supervisor', SUPERVISOR)
        self.binary = Path(shutil.which('sleep')).resolve()
        self.digest = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        key = self.runtime / 'http-api.key'
        key.write_text(FIXTURE_KEY + '\n')
        key.chmod(0o600)

    def tearDown(self):
        self.temp.cleanup()

    def test_contended_bootstrap_lock_returns_before_outer_timeout(self):
        with (self.runtime / 'bootstrap.lock').open('w') as lock:
            (self.runtime / 'bootstrap.lock').chmod(0o600)
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = subprocess.run([sys.executable, str(SUPERVISOR), '--binary', str(self.binary),
                                     '--runtime-dir', str(self.runtime), '--expected-sha256', self.digest,
                                     '--timeout', '0.25'], text=True, capture_output=True, timeout=2)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, '')
        self.assertNotIn(FIXTURE_KEY, result.stderr)

    def test_unhealthy_existing_writer_is_not_retired_or_duplicated(self):
        ready = self.runtime / 'ready.json'
        ready.write_text('{"schema_version": 1}')
        ready.chmod(0o600)
        with patch.object(self.module, '_matches_release', return_value=(os.getpid(), 'http://127.0.0.1:41000')), \
                patch.object(self.module, '_probe', return_value=False), \
                patch.object(self.module, '_process_runtime_matches', return_value=True), \
                patch.object(self.module, '_runtime_writer_present', return_value=True), \
                patch.object(self.module, '_identity', return_value=(os.getpid(), str(self.binary), self.digest)), \
                patch.object(self.module, '_wait_for_exit', return_value=True, create=True), \
                patch.object(self.module.os, 'kill') as kill, \
                patch.object(self.module.time, 'sleep'), \
                patch.object(self.module.subprocess, 'Popen', side_effect=self.module.SupervisorError('fixture')) as spawn:
            with self.assertRaises(self.module.SupervisorError):
                self.module.ensure_server(self.binary, self.runtime, self.digest, 0.15)
        kill.assert_not_called()
        spawn.assert_not_called()

    def test_corrupt_stale_ready_does_not_discard_store_and_can_bootstrap(self):
        ready = self.runtime / 'ready.json'
        ready.write_text('not-json')
        ready.chmod(0o600)
        store = self.runtime / 'system' / 'personal.db'
        store.parent.mkdir(mode=0o700)
        store.write_text('preserved fixture data')
        with patch.object(self.module, '_runtime_writer_present', return_value=False, create=True), \
                patch.object(self.module.subprocess, 'Popen', side_effect=self.module.SupervisorError('fixture')) as spawn:
            with self.assertRaises(self.module.SupervisorError):
                self.module.ensure_server(self.binary, self.runtime, self.digest, 0.25)
        self.assertEqual(spawn.call_count, 1)
        self.assertEqual(store.read_text(), 'preserved fixture data')

    def test_private_state_and_log_symlinks_are_rejected(self):
        target = self.root / 'personal'
        target.write_text('preserved fixture data')
        target.chmod(0o600)
        for name, reader in [('ready.json', self.module._read_ready), ('server.log', self.module._open_log)]:
            path = self.runtime / name
            path.symlink_to(target)
            with self.assertRaises(self.module.SupervisorError):
                reader(path)
        self.assertEqual(target.read_text(), 'preserved fixture data')

    def test_key_is_automatically_provisioned_once_and_reused(self):
        key = self.runtime / 'fresh.key'
        first = self.module._ensure_key(key)
        self.assertGreaterEqual(len(first), self.module.KEY_MIN_BYTES)
        self.assertTrue(first == self.module._ensure_key(key))
        self.assertEqual(key.stat().st_mode & 0o777, 0o600)

    def test_new_key_and_ready_snapshot_remain_private_under_hostile_umask(self):
        key = self.runtime / 'hostile.key'
        ready = self.runtime / 'hostile-ready.json'
        prior = os.umask(0o777)
        try:
            self.assertGreaterEqual(len(self.module._ensure_key(key)), self.module.KEY_MIN_BYTES)
            self.module._write_ready(ready, {'schema_version': 1, 'pid': 100, 'process_start_id': 'fixture',
                                           'executable': {'path': str(self.binary), 'sha256': self.digest},
                                           'url': 'http://127.0.0.1:41000'})
        finally:
            os.umask(prior)
        self.assertEqual(key.stat().st_mode & 0o777, 0o600)
        self.assertEqual(ready.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.module._read_ready(ready)['pid'], 100)

    def test_interrupted_key_publication_is_absent_or_complete_and_retries(self):
        key = self.runtime / 'fresh.key'
        marker = self.root / 'publishing'
        code = '''import importlib.util, sys, time
from pathlib import Path
spec = importlib.util.spec_from_file_location('fixture_key', sys.argv[1])
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
def interrupted(source, destination):
    Path(sys.argv[3]).write_text('publishing')
    time.sleep(30)
m.os.replace = interrupted
m._ensure_key(Path(sys.argv[2]))
'''
        worker = subprocess.Popen([sys.executable, '-c', code, str(SUPERVISOR), str(key), str(marker)],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            deadline = time.monotonic() + 3
            while not marker.exists() and worker.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertTrue(marker.exists())
            self.assertFalse(key.exists())
            worker.kill()
            worker.wait(timeout=2)
            self.assertGreaterEqual(len(self.module._ensure_key(key)), self.module.KEY_MIN_BYTES)
            self.assertEqual(key.stat().st_mode & 0o777, 0o600)
        finally:
            if worker.poll() is None:
                worker.kill()
                worker.wait(timeout=2)

    def test_invalid_stale_private_key_repairs_only_without_a_live_writer(self):
        key = self.runtime / 'http-api.key'
        key.write_text('')
        with patch.object(self.module, '_runtime_writer_present', return_value=False), \
                patch.object(self.module.subprocess, 'Popen', side_effect=self.module.SupervisorError('fixture')):
            with self.assertRaises(self.module.SupervisorError):
                self.module.ensure_server(self.binary, self.runtime, self.digest, 1)
        self.assertGreaterEqual(len(self.module._read_key(key)), self.module.KEY_MIN_BYTES)
        with self.fixture_server(self.binary):
            for missing in (False, True):
                if missing:
                    key.unlink()
                else:
                    key.write_text('')
                with self.assertRaises(self.module.SupervisorError):
                    self.module.ensure_server(self.binary, self.runtime, self.digest, 1)
                self.assertEqual(key.exists(), not missing)
                if not missing:
                    self.assertEqual(key.read_text(), '')

    def test_identity_rejects_foreign_owner_and_pid_reuse(self):
        for owner, start in [(os.geteuid() + 1, 'recorded'), (os.geteuid(), 'reused')]:
            with patch.object(self.module, '_process_owner', return_value=owner), \
                    patch.object(self.module, '_process_start_id', return_value=start):
                with self.assertRaises(self.module.SupervisorError):
                    self.module._identity({'pid': 100, 'process_start_id': 'recorded'})

    def test_writable_runtime_and_ancestor_are_rejected_without_adoption(self):
        for mode in (0o770, 0o777):
            self.runtime.chmod(mode)
            with self.assertRaises(self.module.SupervisorError):
                self.module._private_directory(self.runtime)
            self.assertEqual(self.runtime.stat().st_mode & 0o777, mode)
        self.runtime.chmod(0o700)
        ancestor = self.root / 'untrusted'
        ancestor.mkdir(mode=0o777)
        ancestor.chmod(0o777)
        with self.assertRaises(self.module.SupervisorError):
            self.module._private_directory(ancestor / 'new-state')
        self.assertFalse((ancestor / 'new-state').exists())
        self.assertEqual(ancestor.stat().st_mode & 0o777, 0o777)

    def test_unrelated_nondumpable_process_does_not_block_writer_scan(self):
        proc = MagicMock()
        proc.name = '1234'
        proc.stat.return_value = types.SimpleNamespace(st_uid=os.geteuid())
        proc.__truediv__.return_value.open.return_value.__enter__.return_value.read.return_value = b'unrelated\n'
        with patch.object(self.module.Path, 'iterdir', return_value=[proc]), \
                patch.object(self.module.os, 'readlink', side_effect=PermissionError()) as readlink:
            self.assertFalse(self.module._runtime_writer_present(self.runtime, self.binary))
        readlink.assert_not_called()

    @contextlib.contextmanager
    def legacy_writer(self):
        releases = self.root / 'managed' / 'releases'
        old = releases / 'old' / 'bin' / 'cognee-http-server'
        new = releases / 'new' / 'bin' / 'cognee-http-server'
        for binary in (old, new):
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b'offline executable fixture')
            binary.chmod(0o755)
        legacy = '87d68c608f49e422fbbc6d5a54da288071ccbd77c3dbd74b30345179e54b2518'
        document = {'schema_version': 1, 'pid': 101, 'process_start_id': 'offline-boot:100',
                    'executable': {'path': str(old), 'sha256': legacy}, 'url': 'http://127.0.0.1:41000'}
        self.module._write_ready(self.runtime / 'ready.json', document)
        with patch.object(self.module, 'MANAGED_RELEASES_ROOT', releases), \
                patch.object(self.module, '_identity', return_value=(101, str(old), legacy)) as identity, \
                patch.object(self.module, '_process_digest', return_value=legacy) as digest, \
                patch.object(self.module, '_process_runtime_matches', return_value=True) as runtime, \
                patch.object(self.module, '_runtime_writer_present', return_value=True):
            yield new, document, identity, digest, runtime

    def test_pinned_existing_writer_keeps_pid_key_and_legacy_readiness(self):
        with self.legacy_writer() as (new, document, _identity, digest, _runtime), \
                patch.object(self.module, '_probe', return_value=True) as probe, \
                patch.object(self.module, '_ensure_key') as provision, \
                patch.object(self.module.subprocess, 'Popen') as spawn, \
                patch.object(self.module.os, 'kill') as kill:
            self.assertEqual(self.module.LEGACY_EXISTING_SHA256, document['executable']['sha256'])
            key = (self.runtime / 'http-api.key').read_bytes()
            for _ in range(2):
                self.assertEqual(self.module.ensure_server(new, self.runtime, 'e' * 64, 1), document['url'])
                self.assertEqual(self.module._read_ready(self.runtime / 'ready.json'), document)
                self.assertEqual(self.module._read_ready(self.runtime / 'ready-backup.json'), document)
                self.assertTrue((self.runtime / 'http-api.key').read_bytes() == key)
            self.assertEqual(probe.call_args.args, (document['url'], FIXTURE_KEY))
            self.assertEqual(digest.call_args.args, (document['pid'],))
            provision.assert_not_called()
            spawn.assert_not_called()
            kill.assert_not_called()

    def test_legacy_writer_rejects_unknown_digest_foreign_path_changed_hash_and_auth(self):
        for failure in ('unknown_digest', 'foreign_path', 'changed_hash', 'auth', 'runtime'):
            with self.subTest(failure=failure), self.legacy_writer() as (new, document, identity, digest, runtime), \
                    patch.object(self.module, '_probe', return_value=failure != 'auth'), \
                    patch.object(self.module, '_ensure_key') as provision, \
                    patch.object(self.module.subprocess, 'Popen') as spawn, \
                    patch.object(self.module.os, 'kill') as kill:
                if failure == 'unknown_digest':
                    identity.return_value = (101, document['executable']['path'], 'd' * 64)
                elif failure == 'foreign_path':
                    identity.return_value = (101, str(self.root / 'foreign/bin/cognee-http-server'),
                                             document['executable']['sha256'])
                elif failure == 'changed_hash':
                    digest.return_value = 'd' * 64
                elif failure == 'runtime':
                    runtime.return_value = False
                key = (self.runtime / 'http-api.key').read_bytes()
                with self.assertRaises(self.module.SupervisorError):
                    self.module.ensure_server(new, self.runtime, 'e' * 64, 0.2)
                self.assertTrue((self.runtime / 'http-api.key').read_bytes() == key)
                self.assertEqual(self.module._read_ready(self.runtime / 'ready.json'), document)
                provision.assert_not_called()
                spawn.assert_not_called()
                kill.assert_not_called()
            shutil.rmtree(self.root / 'managed')

    def test_new_child_and_cleanup_never_accept_legacy_digest(self):
        with self.legacy_writer() as (new, document, _identity, digest, _runtime), \
                patch.object(self.module, '_existing_server', return_value=None), \
                patch.object(self.module, '_runtime_writer_present', return_value=False), \
                patch.object(self.module, '_read_ready', return_value=document), \
                patch.object(self.module, '_open_log', return_value=contextlib.nullcontext(io.BytesIO())), \
                patch.object(self.module, '_probe', return_value=True) as probe, \
                patch.object(self.module, '_ensure_key') as provision, \
                patch.object(self.module.subprocess, 'Popen') as spawn:
            child = spawn.return_value
            child.pid = document['pid']
            child.poll.return_value = None
            key = (self.runtime / 'http-api.key').read_bytes()
            with self.assertRaises(self.module.SupervisorError):
                self.module.ensure_server(new, self.runtime, 'e' * 64, 0.1)
            self.assertEqual(spawn.call_args.args[0][0], str(new))
            self.assertTrue(spawn.call_args.kwargs['pass_fds'])
            child.terminate.assert_called_once()
            child.wait.assert_called_once_with(timeout=1)
            self.assertTrue((self.runtime / 'http-api.key').read_bytes() == key)
            digest.assert_not_called()
            probe.assert_not_called()
            provision.assert_not_called()

    def test_running_digest_hashes_process_image_with_a_deadline(self):
        payload = b'offline process image'
        with patch.object(self.module.Path, 'open', return_value=io.BytesIO(payload)) as opened:
            self.assertEqual(self.module._process_digest(101), hashlib.sha256(payload).hexdigest())
            opened.assert_called_once_with('rb')
        with patch.object(self.module.Path, 'open', return_value=io.BytesIO(payload)):
            with self.assertRaises(self.module.SupervisorError):
                self.module._process_digest(101, deadline=time.monotonic() - 1)

    @contextlib.contextmanager
    def fixture_server(self, binary):
        child = subprocess.Popen([str(binary), '30'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                 env=dict(os.environ, COGNEE_HTTP_READY_FILE=str(self.runtime / 'ready.json')))
        try:
            yield {'schema_version': 1, 'pid': child.pid,
                   'process_start_id': self.module._process_start_id(child.pid),
                   'executable': {'path': str(binary), 'sha256': self.digest}, 'url': 'http://127.0.0.1:41000'}
        finally:
            child.terminate()
            child.wait(timeout=2)

    def test_compatible_release_reuses_healthy_writer_and_repairs_readiness(self):
        binaries = []
        for version in ('old', 'new'):
            binary = self.root / 'releases' / version / 'bin' / 'cognee-http-server'
            binary.parent.mkdir(parents=True)
            shutil.copy2(self.binary, binary)
            binaries.append(binary)
        old, new = binaries
        with self.fixture_server(old) as document:
            ready = self.runtime / 'ready.json'
            self.module._write_ready(ready, document)
            with (self.runtime / 'bootstrap.lock').open('w') as lock:
                (self.runtime / 'bootstrap.lock').chmod(0o600)
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with patch.object(self.module, '_probe', return_value=True), \
                        patch.object(self.module.subprocess, 'Popen') as spawn:
                    for missing in (False, True):
                        if missing:
                            ready.unlink()
                        url = self.module.ensure_server(new, self.runtime, self.digest, 1)
                        self.assertEqual(url, document['url'])
                        self.assertEqual(self.module._read_ready(ready)['pid'], document['pid'])
                    ready.write_text('corrupt fixture readiness')
                    self.assertEqual(self.module.ensure_server(new, self.runtime, self.digest, 1), document['url'])
                    spawn.assert_not_called()

    def test_verified_store_survives_unsafe_backup_without_overwriting_target(self):
        with self.fixture_server(self.binary) as document:
            self.module._write_ready(self.runtime / 'ready.json', document)
            personal = self.root / 'personal'
            personal.write_text('preserved fixture data')
            (self.runtime / 'ready-backup.json').symlink_to(personal)
            with patch.object(self.module, '_probe', return_value=True), \
                    patch.object(self.module.subprocess, 'Popen') as spawn:
                self.assertEqual(self.module.ensure_server(self.binary, self.runtime, self.digest, 1), document['url'])
                spawn.assert_not_called()
            self.assertEqual(personal.read_text(), 'preserved fixture data')

    def test_runtime_identity_and_compatible_binary_digest_cannot_be_forged(self):
        with self.fixture_server(self.binary) as document:
            self.assertFalse(self.module._process_runtime_matches(document['pid'], self.root / 'different-store'))
        old = self.root / 'releases' / 'old' / 'bin' / 'cognee-http-server'
        new = self.root / 'releases' / 'new' / 'bin' / 'cognee-http-server'
        old.parent.mkdir(parents=True)
        new.parent.mkdir(parents=True)
        old.write_text('not the expected binary')
        with patch.object(self.module, '_identity', return_value=(100, str(old), self.digest)), \
                patch.object(self.module, '_process_digest',
                             return_value=hashlib.sha256(old.read_bytes()).hexdigest()):
            with self.assertRaises(self.module.SupervisorError):
                self.module._matches_release({'url': 'http://127.0.0.1:41000'}, new, self.digest)

    def test_interrupted_launch_child_keeps_writer_lock(self):
        pid_file = self.root / 'fixture.pid'
        code = '''import importlib.util, subprocess, sys, time
from pathlib import Path
spec = importlib.util.spec_from_file_location('fixture_supervisor', sys.argv[1])
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
real_spawn = subprocess.Popen
def spawn(args, **kwargs):
    child = real_spawn([sys.argv[3], '30'], **kwargs)
    Path(sys.argv[5]).write_text(str(child.pid))
    return child
m.subprocess.Popen = spawn
m.ensure_server(Path(sys.argv[3]), Path(sys.argv[2]), sys.argv[4], 20)
'''
        worker = subprocess.Popen([sys.executable, '-c', code, str(SUPERVISOR), str(self.runtime),
                                   str(self.binary), self.digest, str(pid_file)],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        child_pid = None
        child_start = None
        try:
            deadline = time.monotonic() + 3
            while not pid_file.exists() and worker.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertTrue(pid_file.exists())
            child_pid = int(pid_file.read_text())
            child_start = self.module._process_start_id(child_pid)
            worker.terminate()
            worker.wait(timeout=2)
            with (self.runtime / 'bootstrap.lock').open('r+') as lock:
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        finally:
            if worker.poll() is None:
                worker.kill()
                worker.wait(timeout=2)
            if child_pid is not None:
                try:
                    if self.module._process_start_id(child_pid) == child_start:
                        os.kill(child_pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass


class CogneeInjectionTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='apexai-cognee-injection-', dir='/var/tmp')
        self.state = Path(self.temp.name)
        self.grok = load_module('offline_cognee_grok', COGNEE / 'grok-hook.py')
        common = types.ModuleType('_plugin_common')
        names = ('authed_liveness bounded_dim_mismatch_hint clear_slow_streak hook_log mark_server_ready notify '
                 'probe_health record_slow_probe resolve_user server_ready_hint set_session_key slow_streak_threshold '
                 'write_connection_state').split()
        for name in names:
            setattr(common, name, lambda *args, **kwargs: None)
        common.get_session_key = lambda: 'fixture-session'
        common.load_resolved = lambda **kwargs: {'session_id': 'fixture-session', 'user_id': 'fixture-user'}
        common.quiet_hook_output = lambda *args: contextlib.nullcontext()
        common.read_and_reset_save_counter = lambda *args: {'prompt': 1, 'answer': 1}
        common.read_connection_state = lambda: {}
        common.resolve_runtime_mode = lambda: {'mode': 'http', 'base_url': 'http://127.0.0.1:41000'}
        common.resolve_session_key_from_payload = lambda payload: ('fixture-session', 'fixture')
        common.same_connection_target = lambda *args: True
        common.service_url_is_local = lambda *args: False
        common.recall_via_http = lambda *args, **kwargs: [
            {'_source': 'session', 'context': {'fixture': True}, 'created_at': '2026-10-01T00:00:00Z',
             'question': 'Synthetic earlier question', 'answer': 'Synthetic earlier answer'},
            {'_source': 'session', 'created_at': '2026-10-01T00:00:01Z', 'question': 'Generated row'},
            {'_source': 'session', 'context': {'fixture': True}, 'created_at': '2026-12-01T00:00:00Z',
             'question': 'Still in context'},
        ]
        recall_http = types.ModuleType('_recall_http')
        recall_http.DOWN, recall_http.SLOW = 'down', 'slow'
        recall_http.classify_transport_exception = lambda exc: 'down'
        capture = types.ModuleType('_capture_policy')
        capture.redact = lambda value: value
        renderer = types.ModuleType('cognee_statusline_render')
        renderer.render_status_for_host = lambda *args: 'memory ready'
        config = types.ModuleType('config')
        config.ensure_cognee_ready = lambda *args: None
        config.get_dataset = lambda *args: 'fixture-dataset'
        config.get_session_id = lambda *args: 'fixture-session'
        config.load_config = lambda: {}
        client = types.ModuleType('_cognee_client')
        client.breaker_open = lambda *args: (False, 0)
        client.record_success = lambda *args: None
        logs = types.ModuleType('_logfiles')
        logs.append_line = lambda *args: None
        modules = {'_plugin_common': common, '_recall_http': recall_http, '_capture_policy': capture,
                   'cognee_statusline_render': renderer, 'config': config, '_cognee_client': client, '_logfiles': logs}
        self.modules = patch.dict(sys.modules, modules)
        self.modules.start()
        self.environment = patch.dict(os.environ, COGNEE_PLUGIN_STATE_DIR=str(self.state))
        self.environment.start()
        self.recall = load_module('offline_cognee_recall', COGNEE / 'session-context-lookup.py')

    def tearDown(self):
        self.environment.stop()
        self.modules.stop()
        self.temp.cleanup()

    def test_recall_keeps_real_precompaction_qa_model_context_and_dedup(self):
        self.grok.mark_compacted({'sessionId': 'fixture-session'})
        output = asyncio.run(self.recall._run('Synthetic prompt'))
        context = output['hookSpecificOutput']['additionalContext']
        self.assertIn('Synthetic earlier answer', context)
        self.assertNotIn('Generated row', context)
        self.assertNotIn('Still in context', context)
        self.assertNotIn('\n', output['systemMessage'])
        self.assertIsNone(asyncio.run(self.recall._run('Synthetic prompt')))
        self.assertTrue((self.state / 'last_recall/fixture-session.json').exists())

    def test_missing_compaction_never_manufactures_model_context(self):
        self.assertIsNone(asyncio.run(self.recall._run('Synthetic prompt')))

    def test_display_note_matches_turn_and_never_reinjects_or_replays_teardown(self):
        context = 'Q: Synthetic question\nA: Synthetic answer'
        self.recall._record_injection('fixture-session', 'fixture-turn',
                                      {'hookSpecificOutput': {'additionalContext': context}})
        payload = {'sessionId': 'fixture-session', 'promptId': 'fixture-turn'}
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.grok.injection_note(payload)
        note = json.loads(out.getvalue())
        self.assertEqual(set(note), {'systemMessage'})
        self.assertIn(context, note['systemMessage'])
        for change in [{'promptId': 'another-turn'}, {'stopHookActive': True}, {'reason': 'shutdown'}]:
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.grok.injection_note(dict(payload, **change))
            self.assertEqual(out.getvalue(), '')
        self.recall._record_injection('fixture-session', 'fixture-turn', None)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.grok.injection_note(payload)
        self.assertEqual(out.getvalue(), '')

    def test_repackaged_compatible_script_uses_fork_but_changed_base_does_not(self):
        release = self.state / 'repackaged-release'
        script = release / 'scripts' / 'session-context-lookup.py'
        script.parent.mkdir(parents=True)
        base = b'# offline compatible base\n'
        digest = hashlib.sha256(base).hexdigest()
        for compatible in (True, False):
            script.write_bytes(base if compatible else b'# incompatible base\n')
            with patch.dict(os.environ, APEXAI_COGNEE_ACTIVE='1', APEXAI_COGNEE_RELEASE_DIR=str(release)), \
                    patch.dict(self.grok.FORKS, {'session-context-lookup.py': digest}), \
                    patch.object(sys, 'argv', ['grok-hook.py', 'session-context-lookup.py']), \
                    patch.object(sys, 'stdin', types.SimpleNamespace(buffer=io.BytesIO(b'{}'))), \
                    patch.object(self.grok.os, 'dup2'), patch.object(self.grok.os, 'execv') as execute:
                self.assertEqual(self.grok.main(), 0)
            expected = COGNEE / 'session-context-lookup.py' if compatible else script
            self.assertEqual(execute.call_args.args[1][1], str(expected))

    def test_normalization_and_stop_note_hook_are_preserved(self):
        payload = self.grok.normalize({'sessionId': 's', 'promptId': 't', 'toolResult': {'stdout': [79, 75]}})
        self.assertEqual(payload['session_id'], 's')
        self.assertEqual(payload['turn_id'], 't')
        self.assertEqual(payload['tool_response']['stdout'], 'OK')
        hooks = json.loads((COGNEE / 'hooks.json').read_text())['hooks']
        self.assertTrue(any('--injection-note' in h['command'] for g in hooks['Stop'] for h in g['hooks']))


if __name__ == '__main__':
    unittest.main()
