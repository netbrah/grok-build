#!/usr/bin/env python3
"""Offline adversarial tests of private hydration and bounded launch recovery."""
from concurrent.futures import ThreadPoolExecutor
import fcntl
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest

DEPLOY = Path(__file__).resolve().parents[1]


class LangSmithHydratorTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix='apexai-langsmith-hydrator-', dir='/var/tmp')
        self.root = Path(self.temp.name)
        self.runtime = self.root / 'runtime'
        self.extension = self.root / 'extension'
        self.version = '0.1.0-fixture'
        self.release = self.extension / 'releases' / self.version
        (self.release / 'bin').mkdir(parents=True)
        self.binary = self.release / 'bin' / 'langsmith-grok'
        self.binary.write_text('''#!/bin/sh
if [ "$1" = --launch-recovery ]; then
    printf 'wake\\n' >> "$FIXTURE_RECOVERY"
    case "${FIXTURE_RECOVERY_MODE:-ok}" in
        fail) exit 42 ;;
        hang) trap '' TERM; while :; do sleep 1; done ;;
        sleep) sleep 0.2 ;;
    esac
    exit 0
fi
printf 'executable-ok\\n'
''')
        self.binary.chmod(0o755)
        self.hook = self.release / 'hook.sh'
        shutil.copy2(DEPLOY / 'langsmith' / 'hook.sh', self.hook)
        self.hook.chmod(0o755)
        self._manifest()
        (self.extension / 'current').symlink_to(self.release)
        self.recovery = self.root / 'recovery-count'
        self.tools = self.root / 'tools'
        self.tools.mkdir()
        self.env = dict(os.environ, APEXAI_LANGSMITH_EXTENSION_ROOT=str(self.extension),
                        APEXAI_LANGSMITH_LOCAL_ROOT=str(self.runtime), LANGSMITH_API_KEY='fixture-only-key',
                        LANGSMITH_TRACING='true', FIXTURE_RECOVERY=str(self.recovery),
                        FIXTURE_RECOVERY_MODE='ok', OTEL_EXPORTER_OTLP_ENDPOINT='https://fixture.test/native')
        for name in ('APEXAI_LANGSMITH_ACTIVE', 'APEXAI_LANGSMITH_BIN', 'APEXAI_LANGSMITH_ROOT',
                     'APEXAI_LANGSMITH_HOOK', 'APEXAI_LANGSMITH_HOOKS'):
            self.env.pop(name, None)

    def tearDown(self) -> None:
        self.temp.cleanup()

    def _manifest(self) -> None:
        self.digests = {name: hashlib.sha256(path.read_bytes()).hexdigest()
                        for name, path in [('langsmith-grok', self.binary), ('hook.sh', self.hook)]}
        (self.release / 'SHA256SUMS').write_text(
            f'{self.digests["langsmith-grok"]}  bin/langsmith-grok\n{self.digests["hook.sh"]}  hook.sh\n')

    def _hydrate(self, **env: str) -> list[str]:
        script = '''set -euo pipefail
umask "${FIXTURE_UMASK:-077}"
source "$1"
_apx_root=$2
_apx_langsmith_hydrate
printf '%s\\n' "${APEXAI_LANGSMITH_ACTIVE:-0}" "${APEXAI_LANGSMITH_BIN:-}" "${APEXAI_LANGSMITH_HOOK:-}" "${APEXAI_LANGSMITH_ROOT:-}" "$OTEL_EXPORTER_OTLP_ENDPOINT"
'''
        result = subprocess.run(['bash', '-c', script, 'fixture',
                                 str(DEPLOY / 'langsmith' / 'langsmith.sh'), str(DEPLOY)],
                                env=dict(self.env, **env), capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn('fixture-only-key', result.stdout + result.stderr)
        lines = result.stdout.splitlines()
        self.assertEqual(len(lines), 5, result.stdout)
        self.assertEqual(lines[4], 'https://fixture.test/native')
        return lines

    def _active(self, lines: list[str]) -> tuple[Path, Path, Path]:
        self.assertEqual(lines[0], '1')
        binary, hook, runtime = map(Path, lines[1:4])
        for path in (runtime, runtime / 'releases', binary.parent):
            self.assertFalse(path.is_symlink())
            self.assertEqual(path.stat().st_uid, os.getuid())
            self.assertEqual(path.stat().st_mode & 0o7777, 0o700)
        for path in (binary, hook):
            self.assertFalse(path.is_symlink())
            metadata = path.stat()
            self.assertEqual((metadata.st_uid, metadata.st_nlink, metadata.st_mode & 0o7777),
                             (os.getuid(), 1, 0o500))
            self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), self.digests[path.name])
        probe = subprocess.run([str(binary), '--probe'], env=self.env, capture_output=True, text=True, timeout=2)
        self.assertEqual((probe.returncode, probe.stdout, probe.stderr), (0, 'executable-ok\n', ''))
        probe = subprocess.run([str(hook), '--probe'], env=dict(self.env, APEXAI_LANGSMITH_ACTIVE='1',
                               APEXAI_LANGSMITH_BIN=str(binary)), input='{}', capture_output=True, text=True, timeout=2)
        self.assertEqual((probe.returncode, probe.stdout, probe.stderr), (0, '', ''))
        return binary, hook, runtime

    @staticmethod
    def _identity(path: Path) -> tuple[int, ...]:
        metadata = path.stat()
        return (metadata.st_dev, metadata.st_ino, metadata.st_uid, metadata.st_gid, metadata.st_mode,
                metadata.st_nlink, metadata.st_size, metadata.st_mtime_ns, metadata.st_ctime_ns)

    def _count(self) -> int:
        return len(self.recovery.read_text().splitlines()) if self.recovery.exists() else 0

    def _wrapper(self, name: str, body: str) -> dict[str, str]:
        path = self.tools / name
        path.write_text('#!/bin/sh\n' + body)
        path.chmod(0o755)
        return {'PATH': str(self.tools) + os.pathsep + self.env['PATH']}

    def _no_temps(self) -> None:
        self.assertEqual(list(self.runtime.rglob('.apx-copy.*')), [])
        self.assertEqual(list(self.runtime.rglob('.apx-record.*')), [])
        self.assertEqual(list(self.runtime.rglob('.apx-recovery.*')), [])

    def test_hydration_and_recovery_need_no_node_or_bun_on_path(self) -> None:
        for name in ('bash', 'cat', 'chmod', 'cp', 'date', 'flock', 'mkdir', 'mktemp',
                     'mv', 'readlink', 'rm', 'sha256sum', 'stat', 'timeout'):
            executable = shutil.which(name)
            if executable is None:
                self.fail(f'Missing required fixture tool: {name}')
            (self.tools / name).symlink_to(executable)
        self.assertFalse((self.tools / 'node').exists())
        self.assertFalse((self.tools / 'bun').exists())
        self._active(self._hydrate(PATH=str(self.tools)))
        self.assertEqual(self._count(), 1)

    def test_concurrent_first_hydration_and_recovery_are_race_tolerant(self) -> None:
        with ThreadPoolExecutor(max_workers=12) as pool:
            results = list(pool.map(lambda _: self._hydrate(FIXTURE_RECOVERY_MODE='sleep'), range(12)))
        self.assertEqual(len({tuple(lines[1:4]) for lines in results}), 1)
        for lines in results:
            self._active(lines)
        self.assertEqual(self._count(), 1)
        self._no_temps()

    def test_checksum_identical_damaged_modes_get_fresh_executable_inodes(self) -> None:
        binary, hook, _ = self._active(self._hydrate())
        for path in (binary, hook):
            for mode in (0o400, 0o000, 0o600, 0o700, 0o777, 0o4500):
                with self.subTest(path=path.name, mode=oct(mode)):
                    old_inode = path.stat().st_ino
                    path.chmod(mode)
                    lines = self._hydrate()
                    self.assertEqual(Path(lines[1]).parent, binary.parent)
                    self._active(lines)
                    self.assertNotEqual(path.stat().st_ino, old_inode)
        self._no_temps()

    def test_hardlinks_are_replaced_without_modifying_external_aliases(self) -> None:
        binary, hook, _ = self._active(self._hydrate())
        for path in (binary, hook):
            alias = self.root / ('external-' + path.name)
            os.link(path, alias)
            original = (alias.read_bytes(), alias.stat().st_ino, alias.stat().st_mode)
            self._active(self._hydrate())
            self.assertEqual((alias.read_bytes(), alias.stat().st_ino, alias.stat().st_mode), original)
            self.assertNotEqual(path.stat().st_ino, alias.stat().st_ino)
            self.assertEqual(alias.stat().st_nlink, 1)

    def test_missing_and_corrupt_files_are_repaired_in_place(self) -> None:
        binary, hook, _ = self._active(self._hydrate())
        for path in (binary, hook):
            path.unlink()
            self._active(self._hydrate())
            path.chmod(0o700)
            path.write_text('corrupted fixture')
            self._active(self._hydrate())
        self._no_temps()

    @unittest.skipUnless(os.geteuid() == 0, 'Foreign UID fixtures require root; tests never elevate.')
    def test_foreign_owned_target_is_preserved_and_a_safe_generation_is_selected(self) -> None:
        binary, _, _ = self._active(self._hydrate())
        os.chown(binary, 65534, 65534)
        original = (binary.read_bytes(), self._identity(binary))
        safe, _, _ = self._active(self._hydrate())
        self.assertNotEqual(safe.parent, binary.parent)
        self.assertEqual((binary.read_bytes(), self._identity(binary)), original)

    def test_poisoned_roots_and_ancestors_use_a_stable_safe_sibling(self) -> None:
        for poison in ('link', 'public', 'ancestor-link', 'ancestor-public'):
            with self.subTest(poison=poison):
                parent = self.root / poison
                parent.mkdir(mode=0o700)
                sentinel = parent / 'sentinel'
                sentinel.mkdir(mode=0o700)
                marker = sentinel / 'marker'
                marker.write_text('external state')
                canonical = parent / 'runtime'
                if poison == 'link':
                    canonical.symlink_to(sentinel)
                elif poison == 'public':
                    canonical.mkdir(mode=0o777)
                    canonical.chmod(0o777)
                else:
                    ancestor = parent / 'ancestor'
                    if poison == 'ancestor-link':
                        ancestor.symlink_to(sentinel)
                    else:
                        ancestor.mkdir(mode=0o777)
                        ancestor.chmod(0o777)
                    canonical = ancestor / 'runtime'
                original = (marker.read_bytes(), self._identity(marker), self._identity(sentinel))
                lines = self._hydrate(APEXAI_LANGSMITH_LOCAL_ROOT=str(canonical))
                binary, _, safe = self._active(lines)
                self.assertNotEqual(safe, canonical)
                again = self._hydrate(APEXAI_LANGSMITH_LOCAL_ROOT=str(canonical))
                self.assertEqual(again[1:4], lines[1:4])
                self.assertEqual(binary.stat().st_ino, Path(again[1]).stat().st_ino)
                self.assertEqual((marker.read_bytes(), self._identity(marker), self._identity(sentinel)), original)
                if poison == 'public':
                    self.assertEqual(canonical.stat().st_mode & 0o7777, 0o777)
                if poison == 'ancestor-public':
                    self.assertEqual(canonical.parent.stat().st_mode & 0o7777, 0o777)

    def test_poisoned_generation_or_target_keeps_sentinels_and_uses_stable_generation(self) -> None:
        binary, _, runtime = self._active(self._hydrate())
        sentinel = self.root / 'sentinel'
        sentinel.write_text('external sentinel')
        original = (sentinel.read_bytes(), self._identity(sentinel))
        binary.unlink()
        binary.symlink_to(sentinel)
        lines = self._hydrate()
        safe, _, _ = self._active(lines)
        self.assertNotEqual(safe.parent, binary.parent)
        self.assertEqual(self._hydrate()[1:4], lines[1:4])
        self.assertTrue(binary.is_symlink())
        self.assertEqual((sentinel.read_bytes(), self._identity(sentinel)), original)
        safe.parent.chmod(0o777)
        latest, _, selected = self._active(self._hydrate())
        self.assertEqual(selected, runtime)
        self.assertNotEqual(latest.parent, safe.parent)
        self.assertEqual(safe.parent.stat().st_mode & 0o7777, 0o777)

    def test_poisoned_releases_directory_is_preserved_with_safe_root_fallback(self) -> None:
        self.runtime.mkdir(mode=0o700)
        sentinel = self.root / 'external-releases'
        sentinel.mkdir(mode=0o700)
        (self.runtime / 'releases').symlink_to(sentinel)
        original = self._identity(sentinel)
        _, _, selected = self._active(self._hydrate())
        self.assertNotEqual(selected, self.runtime)
        self.assertTrue((self.runtime / 'releases').is_symlink())
        self.assertEqual(self._identity(sentinel), original)
        self.assertEqual(list(sentinel.iterdir()), [])

    def test_valid_private_files_do_not_copy_when_shared_artifacts_are_missing(self) -> None:
        binary, _, _ = self._active(self._hydrate())
        inode = binary.stat().st_ino
        self.binary.unlink()
        self.hook.unlink()
        env = self._wrapper('cp', 'exit 73\n')
        self._active(self._hydrate(**env))
        self.assertEqual(binary.stat().st_ino, inode)

    def test_trusted_last_good_survives_missing_current_manifest_and_entire_source(self) -> None:
        lines = self._hydrate()
        _, _, runtime = self._active(lines)
        state = runtime / 'existing-state'
        state.write_text('pending fixture work')
        pin = runtime / 'last-good'
        self.assertEqual((pin.stat().st_mode & 0o7777, pin.stat().st_nlink), (0o600, 1))
        for path in (self.extension / 'current', self.release / 'SHA256SUMS', self.extension):
            moved = path.with_name(path.name + '.unavailable')
            path.rename(moved)
            try:
                self.assertEqual(self._hydrate()[1:4], lines[1:4])
            finally:
                moved.rename(path)
        self.assertEqual(state.read_text(), 'pending fixture work')

    def test_untrusted_last_good_cannot_activate_without_shared_source(self) -> None:
        self._active(self._hydrate())
        pin = self.runtime / 'last-good'
        original = pin.read_text()
        (self.extension / 'current').unlink()
        for mode in (0o400, 0o000, 0o666):
            pin.chmod(mode)
            self.assertEqual(self._hydrate()[0], '0')
        pin.chmod(0o600)
        alias = self.root / 'pin-alias'
        os.link(pin, alias)
        self.assertEqual(self._hydrate()[0], '0')
        alias.unlink()
        for content in ('1 ../escape version ' + 'a' * 64 + ' ' + 'b' * 64 + '\n',
                        '$(touch ' + str(self.root / 'evaluated') + ')\n', original + 'extra\n'):
            pin.write_text(content)
            self.assertEqual(self._hydrate()[0], '0')
        self.assertFalse((self.root / 'evaluated').exists())
        pin.write_text(original)
        pin.rename(alias)
        pin.symlink_to(alias)
        self.assertEqual(self._hydrate()[0], '0')
        self.assertEqual(alias.read_text(), original)

    def test_symlink_pin_uses_safe_record_and_later_falls_back(self) -> None:
        self._active(self._hydrate())
        pin = self.runtime / 'last-good'
        external = self.root / 'external-pin'
        pin.rename(external)
        pin.symlink_to(external)
        original = (external.read_bytes(), self._identity(external))
        lines = self._hydrate()
        self._active(lines)
        (self.extension / 'current').unlink()
        self.assertEqual(self._hydrate()[1:4], lines[1:4])
        self.assertTrue(pin.is_symlink())
        self.assertEqual((external.read_bytes(), self._identity(external)), original)

    def test_changed_manifest_uses_new_generation_and_preserves_pinned_old_copy(self) -> None:
        binary, _, runtime = self._active(self._hydrate())
        old = (binary.read_bytes(), binary.stat().st_ino)
        self.binary.write_text(self.binary.read_text() + '# new immutable fixture identity\n')
        self._manifest()
        lines = self._hydrate()
        latest, _, selected = self._active(lines)
        self.assertEqual(selected, runtime)
        self.assertNotEqual(latest.parent, binary.parent)
        self.assertEqual((binary.read_bytes(), binary.stat().st_ino), old)
        self.assertEqual(self._hydrate()[1:4], lines[1:4])

    def test_failed_and_signal_interrupted_copies_leave_no_temporary_files(self) -> None:
        for name, body in [('cp', 'for target; do :; done; printf partial > "$target"; exit 73\n'),
                           ('chmod', 'exit 73\n'), ('mv', 'exit 73\n'),
                           ('cp', 'for target; do :; done; printf partial > "$target"; kill -TERM "$PPID"; exit 73\n')]:
            with self.subTest(command=name, interrupted='kill' in body):
                env = self._wrapper(name, body)
                self.assertEqual(self._hydrate(**env)[0], '0')
                self._no_temps()
                (self.tools / name).unlink()
        self._active(self._hydrate())
        self._no_temps()

    def test_restrictive_umask_and_interrupted_temp_creation_remain_reclaimable(self) -> None:
        env = self._wrapper('mktemp', '/usr/bin/mktemp "$@"; kill -KILL "$PPID"; exit 73\n')
        self.assertEqual(self._hydrate(**env, FIXTURE_UMASK='777')[0], '0')
        abandoned = list(self.runtime.rglob('.apx-copy.*'))
        self.assertTrue(abandoned)
        self.assertTrue(all(path.stat().st_mode & 0o7777 == 0o600 for path in abandoned))
        (self.tools / 'mktemp').unlink()
        self._active(self._hydrate())
        self._no_temps()

    def test_sigkill_abandoned_copy_is_reclaimed_on_next_locked_hydration(self) -> None:
        env = self._wrapper('cp', 'for target; do :; done; printf partial > "$target"; kill -KILL "$PPID"; exit 73\n')
        self.assertEqual(self._hydrate(**env)[0], '0')
        self.assertTrue(list(self.runtime.rglob('.apx-copy.*')))
        (self.tools / 'cp').unlink()
        self._active(self._hydrate())
        self._no_temps()

    def test_recovery_future_stamp_and_symlink_stamp_do_not_suppress_scheduling(self) -> None:
        self._active(self._hydrate())
        stamp = self.runtime / 'recovery-started'
        old_inode = stamp.stat().st_ino
        os.utime(stamp, (time.time() + 86400, time.time() + 86400))
        self._active(self._hydrate())
        self.assertEqual(self._count(), 2)
        self.assertNotEqual(stamp.stat().st_ino, old_inode)
        self.assertLessEqual(stamp.stat().st_mtime, time.time())
        external = self.root / 'external-stamp'
        stamp.rename(external)
        stamp.symlink_to(external)
        original = (external.read_bytes(), self._identity(external))
        self._active(self._hydrate())
        self.assertEqual(self._count(), 3)
        self._active(self._hydrate())
        self.assertEqual(self._count(), 3)
        self.assertTrue(stamp.is_symlink())
        self.assertEqual((external.read_bytes(), self._identity(external)), original)

    def test_recovery_failed_schedule_is_not_stamped_and_retries(self) -> None:
        for count in (1, 2):
            self._active(self._hydrate(FIXTURE_RECOVERY_MODE='fail'))
            self.assertEqual(self._count(), count)
            self.assertFalse((self.runtime / 'recovery-started').exists())
        self._active(self._hydrate())
        self.assertEqual(self._count(), 3)
        self.assertTrue((self.runtime / 'recovery-started').exists())

    def test_hanging_recovery_is_killed_without_deactivating_valid_hooks(self) -> None:
        started = time.monotonic()
        self._active(self._hydrate(FIXTURE_RECOVERY_MODE='hang'))
        self.assertLess(time.monotonic() - started, 6)
        self.assertFalse((self.runtime / 'recovery-started').exists())
        self._active(self._hydrate())
        self.assertEqual(self._count(), 2)
        self.assertTrue((self.runtime / 'recovery-started').exists())

    def test_recovery_busy_lock_and_poisoned_lock_do_not_block_or_touch_sentinels(self) -> None:
        self._active(self._hydrate())
        stamp = self.runtime / 'recovery-started'
        os.utime(stamp, (0, 0))
        lock = self.runtime / '.recovery-lock'
        with lock.open('rb') as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            started = time.monotonic()
            self._active(self._hydrate())
            self.assertLess(time.monotonic() - started, 2)
            self.assertEqual(self._count(), 1)
        external = self.root / 'external-lock'
        lock.rename(external)
        lock.symlink_to(external)
        original = (external.read_bytes(), self._identity(external))
        self._active(self._hydrate())
        self.assertEqual(self._count(), 2)
        self.assertTrue(lock.is_symlink())
        self.assertEqual((external.read_bytes(), self._identity(external)), original)

    def test_hydration_cannot_reclaim_an_inflight_recovery_stamp(self) -> None:
        ready = self.root / 'stamp-ready'
        env = self._wrapper('mv', '''for target; do :; done
case "$target" in
    */recovery-started) : > "$FIXTURE_STAMP_READY"; sleep 0.5 ;;
esac
exec /usr/bin/mv "$@"
''')
        with ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(self._hydrate, **env, FIXTURE_STAMP_READY=str(ready))
            deadline = time.monotonic() + 3
            while not ready.exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue(ready.exists())
            self._active(self._hydrate())
            self._active(first.result(timeout=5))
        self.assertEqual(self._count(), 1)
        self.assertTrue((self.runtime / 'recovery-started').exists())
        self._no_temps()

    def test_unavailable_new_release_keeps_the_old_pinned_release_and_state(self) -> None:
        lines = self._hydrate()
        old_binary, _, runtime = self._active(lines)
        original = self._identity(old_binary)
        state = runtime / 'existing-state'
        state.write_text('pending work')
        newer = self.extension / 'releases' / '0.2.0-fixture'
        newer.mkdir()
        shutil.copy2(self.release / 'SHA256SUMS', newer / 'SHA256SUMS')
        current = self.extension / 'current'
        current.unlink()
        current.symlink_to(newer)
        self.assertEqual(self._hydrate()[1:4], lines[1:4])
        self.assertEqual(self._identity(old_binary), original)
        self.assertEqual(state.read_text(), 'pending work')

    def test_abandoned_temp_symlinks_and_hardlinks_are_never_reclaimed(self) -> None:
        binary, _, _ = self._active(self._hydrate())
        external = self.root / 'external-temp'
        external.write_text('external sentinel')
        external.chmod(0o600)
        link = binary.parent / '.apx-copy.symlink1'
        link.symlink_to(external)
        hardlink = binary.parent / '.apx-copy.hardlnk1'
        os.link(external, hardlink)
        original = (external.read_bytes(), self._identity(external))
        self._active(self._hydrate())
        self.assertTrue(link.is_symlink())
        self.assertTrue(hardlink.exists())
        self.assertEqual((external.read_bytes(), self._identity(external)), original)

    def test_abandoned_generation_is_cleaned_when_shared_current_disappears(self) -> None:
        lines = self._hydrate()
        self._active(lines)
        newer = self.extension / 'releases' / '0.2.0-fixture'
        shutil.copytree(self.release, newer)
        current = self.extension / 'current'
        current.unlink()
        current.symlink_to(newer)
        env = self._wrapper('cp', 'for target; do :; done; printf partial > "$target"; kill -KILL "$PPID"; exit 73\n')
        self.assertEqual(self._hydrate(**env)[1:4], lines[1:4])
        self.assertTrue(list(self.runtime.rglob('.apx-copy.*')))
        current.unlink()
        self._active(self._hydrate())
        self._no_temps()

    def test_source_artifact_directory_symlink_is_not_copied(self) -> None:
        self._active(self._hydrate())
        external = self.release / 'external-bin'
        (self.release / 'bin').rename(external)
        (self.release / 'bin').symlink_to(external)
        original = self._identity(external / 'langsmith-grok')
        self._active(self._hydrate())
        self.assertEqual(self._hydrate(APEXAI_LANGSMITH_LOCAL_ROOT=str(self.root / 'fresh-runtime'))[0], '0')
        self.assertEqual(self._identity(external / 'langsmith-grok'), original)


if __name__ == '__main__':
    unittest.main()
