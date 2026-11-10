#!/usr/bin/env python3
"""Offline ownership, atomic copy and recovery tests for managed Cognee hooks."""
import concurrent.futures
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import time
import unittest

COGNEE = Path(__file__).resolve().parents[1] / 'cognee'


class CogneeHookCopyTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='apexai-cognee-hooks-test-', dir='/var/tmp')
        self.root = Path(self.temp.name)
        self.home = self.root / 'home'
        self.home.mkdir(mode=0o700)
        self.target = self.home / '.apexai/hooks/cognee.json'
        self.source = COGNEE / 'hooks.json'
        self.expected = self.source.read_bytes()

    def tearDown(self):
        self.temp.cleanup()

    def install(self, *, source=None, success=True):
        command = ['bash', '-c', 'set -euo pipefail; source "$1"; _apx_cognee_copy_hooks "$2" "$3"',
                   'private-hook-copy', str(COGNEE / 'cognee.sh'), str(source or self.source), str(self.target)]
        result = subprocess.run(command, capture_output=True, timeout=8)
        self.assertEqual(result.stdout, b'')
        if success:
            self.assertEqual(result.returncode, 0)
            self.assertEqual(result.stderr, b'')
            self.assert_private_copy()
        else:
            self.assertNotEqual(result.returncode, 0)
        return result

    def assert_private_copy(self):
        metadata = self.target.lstat()
        self.assertTrue(stat.S_ISREG(metadata.st_mode))
        self.assertEqual(metadata.st_uid, os.geteuid())
        self.assertEqual(stat.S_IMODE(metadata.st_mode), 0o600)
        self.assertEqual(metadata.st_nlink, 1)
        self.assertEqual(self.target.read_bytes(), self.expected)
        self.assertEqual(stat.S_IMODE(self.target.parent.stat().st_mode), 0o700)

    def test_cold_copy_and_unchanged_reuse(self):
        self.install()
        first = self.target.stat()
        self.install()
        after = self.target.stat()
        self.assertEqual((first.st_ino, first.st_mtime_ns), (after.st_ino, after.st_mtime_ns))

    def test_deleted_edited_and_readonly_files_self_heal(self):
        self.install()
        self.target.unlink()
        self.install()
        self.target.write_text('{invalid user edit')
        self.install()
        self.target.chmod(0o400)
        self.install()

    def test_owned_symlinks_are_replaced_without_touching_targets(self):
        personal = self.root / 'personal.txt'
        personal.write_text('preserved personal fixture')
        personal.chmod(0o644)
        before = personal.stat()
        self.target.parent.mkdir(parents=True, mode=0o700)
        for source in (personal, self.root / 'missing', self.source):
            with self.subTest(source=source.name):
                self.target.symlink_to(source)
                self.install()
                self.target.unlink()
        after = personal.stat()
        self.assertEqual(personal.read_text(), 'preserved personal fixture')
        self.assertEqual((before.st_ino, before.st_mode, before.st_mtime_ns, before.st_ctime_ns),
                         (after.st_ino, after.st_mode, after.st_mtime_ns, after.st_ctime_ns))

    def test_hardlink_repair_leaves_the_other_file_unchanged(self):
        personal = self.root / 'personal.json'
        personal.write_text('preserved hardlink fixture')
        personal.chmod(0o644)
        self.target.parent.mkdir(parents=True, mode=0o700)
        os.link(personal, self.target)
        before = personal.stat()
        self.install()
        self.assertEqual(personal.read_text(), 'preserved hardlink fixture')
        self.assertEqual(personal.stat().st_mode, before.st_mode)
        self.assertNotEqual(personal.stat().st_ino, self.target.stat().st_ino)

    def test_unrelated_hook_files_are_preserved(self):
        self.install()
        other = self.target.parent / 'personal.json'
        other.write_text('{"hooks": {}}')
        before = other.stat()
        self.target.write_text('damaged fixture')
        self.install()
        self.assertEqual(other.read_text(), '{"hooks": {}}')
        self.assertEqual(other.stat().st_ino, before.st_ino)

    def test_parent_symlink_is_rejected_without_target_mutation(self):
        personal = self.root / 'personal-hooks'
        personal.mkdir(mode=0o755)
        (self.home / '.apexai').mkdir(mode=0o700)
        self.target.parent.symlink_to(personal)
        before = personal.stat()
        self.install(success=False)
        self.assertFalse((personal / 'cognee.json').exists())
        self.assertEqual(personal.stat().st_mode, before.st_mode)
        self.assertTrue(self.target.parent.is_symlink())

    def test_writable_parent_and_unexpected_directory_are_preserved(self):
        self.install()
        self.target.parent.chmod(0o777)
        self.install(success=False)
        self.assertEqual(stat.S_IMODE(self.target.parent.stat().st_mode), 0o777)
        self.target.parent.chmod(0o700)
        self.target.unlink()
        self.target.mkdir(mode=0o700)
        (self.target / 'personal').write_text('preserved directory fixture')
        self.install(success=False)
        self.assertEqual((self.target / 'personal').read_text(), 'preserved directory fixture')

    def test_invalid_oversized_symlink_and_fifo_sources_fail_before_install(self):
        bad = self.root / 'bad-source'
        for content in (b'[]', b'{invalid', b'x' * 65537):
            bad.write_bytes(content)
            self.install(source=bad, success=False)
            self.assertFalse(self.target.exists())
        bad.unlink()
        bad.symlink_to(self.source)
        self.install(source=bad, success=False)
        bad.unlink()
        os.mkfifo(bad, 0o600)
        started = time.monotonic()
        self.install(source=bad, success=False)
        self.assertLess(time.monotonic() - started, 2)
        self.assertFalse(self.target.exists())

    def test_concurrent_cold_copy_and_repair_are_atomic(self):
        for cold in (True, False):
            if not cold:
                self.target.write_text('{damaged concurrent fixture')
            with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
                futures = [pool.submit(self.install) for _ in range(12)]
                for future in futures:
                    future.result(timeout=12)
            self.assert_private_copy()
            self.assertFalse(list(self.target.parent.glob('.cognee-hooks-*')))

    def test_foreign_owned_reserved_file_is_preserved(self):
        self.install()
        own = os.geteuid()
        foreign = 201733 if own == 100127 else 100127

        def change_owner(uid):
            if own == 0:
                os.chown(self.target, uid, -1, follow_symlinks=False)
                return True
            sudo = shutil.which('sudo')
            if not sudo:
                return False
            result = subprocess.run([sudo, '-n', 'chown', '--no-dereference', '--', str(uid), str(self.target)],
                                    capture_output=True, timeout=5)
            return result.returncode == 0

        if not change_owner(foreign):
            self.skipTest('private foreign-owner fixture requires noninteractive chown permission')
        try:
            before = self.target.lstat()
            self.install(success=False)
            after = self.target.lstat()
            self.assertEqual((before.st_ino, before.st_mode, before.st_uid, before.st_ctime_ns),
                             (after.st_ino, after.st_mode, after.st_uid, after.st_ctime_ns))
        finally:
            self.assertTrue(change_owner(own))
        self.assert_private_copy()


if __name__ == '__main__':
    unittest.main()
