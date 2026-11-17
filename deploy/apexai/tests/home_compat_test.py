#!/usr/bin/env python3
"""Exercise fleet home migration through the real launcher in disposable homes."""

import concurrent.futures
import fcntl
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import unittest


DEPLOY = Path(__file__).resolve().parents[1]


class HomeCompatibilityTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="apexai-home-test-")
        self.root = Path(self.temp.name)
        self.home = self.root / "home with spaces"
        self.home.mkdir()
        self.deployment = self.root / "deployment"
        (self.deployment / "bin").mkdir(parents=True)
        for name in ("apexai.sh", "install.sh", "home-compat.sh"):
            if (DEPLOY / name).exists():
                shutil.copy2(DEPLOY / name, self.deployment / name)
        self.launcher = self.deployment / "apexai.sh"
        self.launcher.chmod(0o755)
        (self.deployment / "managed_config.toml").touch()
        self.shared = self.root / "shared"
        self.shared.mkdir()
        (self.shared / "apex").write_text(
            "[[ ${APEX_OPSEC_TEST_MODE:-} == 1 ]] || return 91\n"
            "_opsec_mcp_env_decode() { return 0; }\nreturn 0\n"
        )
        binary = self.deployment / "bin/apexai"
        binary.write_text(
            "#!/usr/bin/env bash\nset -eu\n"
            'printf \'%s\\n\' "$GROK_HOME" "$GROK_MANAGED_CONFIG_PATH" "$@" '
            '> "$APEXAI_TEST_CAPTURE"\n'
        )
        binary.chmod(0o755)
        self.capture = self.root / "capture"
        self.rc = self.home / ".bashrc"
        self.rc.write_text("# existing user configuration\n")
        self.env = dict(os.environ, HOME=str(self.home),
                        APEX_LLM_PROXY_KEY="fake-test-key", APEXAI_SKIP_KEY_VALIDATE="1",
                        APEXAI_SHARED_APEX_ROOT=str(self.shared),
                        APEXAI_TEST_CAPTURE=str(self.capture),
                        APEXAI_NFS_LAUNCHER=str(self.launcher))
        self.env.pop("APEXAI_HOME", None)
        self.env.pop("BASH_ENV", None)

    def tearDown(self):
        # Permission tests must not prevent removal of their disposable homes.
        for path in (self.home, self.home / ".apexai", self.rc):
            if path.exists() and not path.is_symlink():
                path.chmod(0o700 if path.is_dir() else 0o600)
        self.temp.cleanup()

    @property
    def legacy(self):
        return self.home / ".grok"

    @property
    def canonical(self):
        return self.home / ".apexai"

    def run_launcher(self, *args, env=None, success=True):
        result = subprocess.run([str(self.launcher), *args], env=env or self.env,
                                text=True, capture_output=True, timeout=25)
        if success:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("fake-test-key", result.stdout + result.stderr)
        return result

    def populate(self):
        (self.legacy / "docs").mkdir(parents=True)
        (self.legacy / "docs/custom.md").write_text("original legacy document\n")
        (self.legacy / "config.toml").write_text("legacy MCP configuration\n")
        (self.legacy / ".hidden").write_bytes(b"\x00original\xff")
        self.legacy.chmod(0o750)
        self.canonical.mkdir()
        (self.canonical / "config.toml").write_text("canonical configuration\n")

    def backups(self):
        return sorted(self.home.glob(".grok.bk.*"))

    def assert_aliases(self):
        self.assertTrue(self.legacy.is_symlink(), "legacy home must be a symlink")
        self.assertEqual(self.legacy.resolve(), self.canonical.resolve())
        apexai = self.canonical / "bin/apexai"
        grok = self.canonical / "bin/grok"
        self.assertTrue(apexai.is_symlink(), "apexai must use the fleet wrapper")
        self.assertTrue(grok.is_symlink(), "grok must be a compatibility command")
        self.assertEqual(apexai.resolve(), self.launcher.resolve())
        self.assertEqual(grok.resolve(), self.launcher.resolve())

    def shim(self, name, body):
        directory = self.root / "shims"
        directory.mkdir(exist_ok=True)
        command = directory / name
        # An absolute interpreter also permits a shim named bash without
        # recursively finding itself through /usr/bin/env.
        command.write_text("#!/usr/bin/bash\n" + body + "\n")
        command.chmod(0o755)
        return dict(self.env, PATH=str(directory) + ":" + self.env["PATH"])

    def test_absent_home_aliases_mcp_state_and_repeat_is_unchanged(self):
        self.run_launcher("--one", "two words")
        self.assert_aliases()
        self.assertEqual(self.capture.read_text().splitlines()[2:], ["--one", "two words"])
        (self.legacy / "config.toml").write_text("one shared MCP configuration\n")
        self.assertEqual((self.canonical / "config.toml").read_text(),
                         "one shared MCP configuration\n")
        first = self.rc.read_bytes()
        first_stat = self.rc.stat()
        self.run_launcher()
        self.assertEqual(self.rc.read_bytes(), first)
        self.assertEqual(self.rc.stat().st_mtime_ns, first_stat.st_mtime_ns)
        self.assertEqual(self.backups(), [])
        self.assertEqual(first.count(b"# >>> APEXAI grok compatibility >>>"), 1)

    def test_real_home_is_archived_once_without_merging_configuration(self):
        self.populate()
        original_inode = self.legacy.stat().st_ino
        first = self.run_launcher()
        self.assert_aliases()
        backup, = self.backups()
        self.assertEqual(backup.stat().st_ino, original_inode)
        self.assertEqual(backup.stat().st_mode & 0o777, 0o750)
        self.assertEqual((backup / ".hidden").read_bytes(), b"\x00original\xff")
        self.assertEqual((backup / "docs/custom.md").read_text(), "original legacy document\n")
        self.assertEqual((backup / "config.toml").read_text(), "legacy MCP configuration\n")
        self.assertEqual((self.canonical / "config.toml").read_text(), "canonical configuration\n")
        self.assertIn(str(backup), first.stderr)
        self.run_launcher()
        self.assertEqual(self.backups(), [backup])

    def test_empty_real_home_is_preserved_too(self):
        self.legacy.mkdir()
        self.run_launcher()
        self.assert_aliases()
        backup, = self.backups()
        self.assertEqual(list(backup.iterdir()), [])

    def legacy_readlink_env(self):
        return self.shim('readlink', '''
case "$1" in
    -z|--zero) printf 'readlink: invalid option -- z\n' >&2; exit 1 ;;
esac
exec /usr/bin/readlink "$@"
''')

    def test_legacy_readlink_migrates_valid_command_links(self):
        self.populate()
        (self.canonical / 'bin').mkdir()
        (self.canonical / 'bin/apexai').symlink_to(self.launcher)
        (self.canonical / 'bin/grok').symlink_to('apexai')
        result = self.run_launcher('--help', 'two words', env=self.legacy_readlink_env())
        self.assert_aliases()
        self.assertNotIn('cannot resolve', result.stderr)
        backup, = self.backups()
        self.assertEqual((backup / 'docs/custom.md').read_text(), 'original legacy document\n')
        self.assertEqual(self.capture.read_text().splitlines()[2:], ['--help', 'two words'])

    def test_legacy_readlink_preserves_newlines_when_checking_reverse_links(self):
        self.populate()
        redirect = self.root / 'redirect\n\n'
        redirect.symlink_to(self.legacy / 'docs')
        (self.canonical / 'docs').symlink_to(redirect)
        result = self.run_launcher(env=self.legacy_readlink_env())
        self.assertFalse(self.legacy.is_symlink())
        self.assertEqual(self.backups(), [])
        self.assertEqual((self.canonical / 'docs/custom.md').read_text(), 'original legacy document\n')
        self.assertIn('depends on that home', result.stderr)
        self.assertNotIn('cannot resolve', result.stderr)

    def test_failed_readlink_preserves_legacy_home_and_still_launches(self):
        self.populate()
        (self.canonical / 'bin').mkdir()
        (self.canonical / 'bin/apexai').symlink_to(self.launcher)
        env = self.shim('readlink', '''
[[ "$1" == -f ]] || exit 1
exec /usr/bin/readlink "$@"
''')
        result = self.run_launcher(env=env)
        self.assertFalse(self.legacy.is_symlink())
        self.assertEqual(self.backups(), [])
        self.assertEqual((self.legacy / 'docs/custom.md').read_text(), 'original legacy document\n')
        self.assertIn('cannot resolve', result.stderr)
        self.assertTrue(self.capture.exists())

    def test_correct_relative_home_link_is_not_rewritten(self):
        self.canonical.mkdir()
        self.legacy.symlink_to(".apexai")
        self.run_launcher()
        self.assertEqual(os.readlink(self.legacy), ".apexai")
        self.assert_aliases()
        self.assertEqual(self.backups(), [])

    def test_conflicting_legacy_file_and_links_are_preserved(self):
        for kind in ("file", "link", "dangling"):
            with self.subTest(kind=kind):
                if kind == "file":
                    self.legacy.write_text("legacy file\n")
                else:
                    other = self.root / ("other-" + kind)
                    if kind == "link":
                        other.mkdir()
                        (other / "state").write_text("untouched\n")
                    self.legacy.symlink_to(other)
                before = self.legacy.lstat()
                result = self.run_launcher()
                self.assertEqual(self.legacy.lstat().st_ino, before.st_ino)
                self.assertIn("preserving", result.stderr)
                self.assertEqual(self.backups(), [])
                self.legacy.unlink()

    def test_reverse_and_nested_canonical_links_are_not_broken(self):
        for nested in (False, True):
            with self.subTest(nested=nested):
                self.legacy.mkdir(exist_ok=True)
                target = self.legacy / "active" if nested else self.legacy
                target.mkdir(exist_ok=True)
                (target / "state").write_text("canonical state\n")
                self.canonical.symlink_to(target)
                self.run_launcher(success=False)
                self.assertFalse(self.legacy.is_symlink())
                self.assertEqual((self.canonical / "state").read_text(), "canonical state\n")
                self.assertEqual(self.backups(), [])
                self.assertFalse(self.capture.exists())
                self.canonical.unlink()

    def test_independent_canonical_symlink_is_supported(self):
        other = self.root / "independent-home"
        other.mkdir()
        (other / "state").write_text("canonical state\n")
        self.canonical.symlink_to(other)
        self.legacy.mkdir()
        self.run_launcher()
        self.assert_aliases()
        self.assertTrue(self.canonical.is_symlink())
        self.assertEqual((other / "state").read_text(), "canonical state\n")

    def test_indirect_canonical_root_hop_through_legacy_home_is_preserved(self):
        self.legacy.mkdir()
        external = self.root / "external-canonical"
        external.mkdir()
        (external / "state").write_text("canonical state\n")
        (self.legacy / "redirect").symlink_to(external)
        self.canonical.symlink_to(self.legacy / "redirect")
        self.run_launcher(success=False)
        self.assertFalse(self.legacy.is_symlink())
        self.assertEqual((self.canonical / "state").read_text(), "canonical state\n")
        self.assertEqual(self.backups(), [])
        self.assertFalse(self.capture.exists())

    def test_child_links_that_depend_on_legacy_home_prevent_migration(self):
        for kind in ("absolute", "relative", "nested", "indirect", "dangling"):
            with self.subTest(kind=kind):
                home = self.root / ("dependency-" + kind)
                canonical = home / ".apexai"
                legacy = home / ".grok"
                (legacy / "docs").mkdir(parents=True)
                (legacy / "docs/state").write_text("legacy document\n")
                canonical.mkdir()
                link = canonical / "docs"
                target = legacy / "docs"
                if kind == "relative":
                    target = "../.grok/docs"
                elif kind == "nested":
                    (canonical / "skills/example").mkdir(parents=True)
                    link = canonical / "skills/example/docs"
                elif kind == "indirect":
                    # The final resolved path is canonical, but resolving it
                    # still traverses .grok. Renaming that home creates a loop.
                    (canonical / "real-docs").mkdir()
                    (canonical / "real-docs/state").write_text("canonical document\n")
                    (legacy / "redirect").symlink_to(canonical / "real-docs")
                    external = home / "external"
                    external.symlink_to(legacy / "redirect")
                    target = external
                elif kind == "dangling":
                    target = legacy / "missing-docs"
                link.symlink_to(target)
                before = link.lstat().st_ino
                result = self.run_launcher(env=dict(self.env, HOME=str(home)))
                self.assertFalse(legacy.is_symlink(), "dependent legacy home was renamed")
                self.assertEqual(list(home.glob(".grok.bk.*")), [])
                self.assertEqual(link.lstat().st_ino, before)
                self.assertIn("depends", result.stderr)
                self.assertEqual((legacy / "docs/state").read_text(), "legacy document\n")

    def test_fifo_bashrc_cannot_block_import_or_stale_key_refresh(self):
        self.rc.unlink()
        os.mkfifo(self.rc)
        for refresh in (False, True):
            with self.subTest(refresh=refresh):
                env = self.shim("curl", "printf 403") if refresh else dict(self.env)
                if refresh:
                    env.pop("APEXAI_SKIP_KEY_VALIDATE", None)
                    env.pop("APEX_SKIP_KEY_VALIDATE", None)
                process = subprocess.Popen([str(self.launcher)], env=env, text=True,
                                           stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                           start_new_session=True)
                try:
                    try:
                        stdout, stderr = process.communicate(timeout=3)
                    except subprocess.TimeoutExpired:
                        self.fail("launcher blocked while reading a FIFO .bashrc")
                    self.assertEqual(process.returncode, 0, stderr)
                    self.assertNotIn("fake-test-key", stdout + stderr)
                    self.assertTrue(self.rc.is_fifo())
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.communicate(timeout=3)

    def test_path_promotes_canonical_bin_past_stale_binary_without_duplicates(self):
        self.run_launcher()
        stale = self.root / "stale-bin"
        stale.mkdir()
        (stale / "grok").write_text("#!/bin/sh\nexit 72\n")
        (stale / "grok").chmod(0o755)
        canonical_bin = str(self.canonical / "bin")
        env = dict(self.env, PATH=":".join((str(stale), canonical_bin, "/usr/bin", "/bin", canonical_bin)))
        self.capture.unlink()
        result = subprocess.run(["bash", "--noprofile", "--norc", "-c",
                                 '. "$HOME/.bashrc"; . "$HOME/.bashrc"; '
                                 'command grok --canonical-first; printf "%s" "$PATH"'],
                                env=env, text=True, capture_output=True, timeout=25)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.capture.exists(), "stale grok binary won PATH resolution")
        self.assertEqual(self.capture.read_text().splitlines()[2:], ["--canonical-first"])
        self.assertEqual(result.stdout.split(":")[0], canonical_bin)
        self.assertEqual(result.stdout.split(":").count(canonical_bin), 1)

    def test_altered_and_incomplete_managed_blocks_are_reported_and_preserved(self):
        self.run_launcher()
        managed = self.rc.read_text()
        variants = (
            managed.replace('alias grok=', 'alias user_grok='),
            "# <<< APEXAI grok compatibility <<<\n",
            "# >>> APEXAI grok compatibility >>>\n",
            managed + managed,
        )
        for contents in variants:
            with self.subTest(contents=contents):
                self.rc.write_text(contents)
                result = self.run_launcher()
                self.assertEqual(self.rc.read_text(), contents)
                self.assertIn("preserving", result.stderr)

    def test_installer_preserves_nonregular_login_bridge_paths(self):
        for kind in ("directory", "dangling", "fifo"):
            with self.subTest(kind=kind):
                path = self.home / ".bash_profile"
                if kind == "directory":
                    path.mkdir()
                elif kind == "dangling":
                    path.symlink_to("missing-profile")
                else:
                    os.mkfifo(path)
                before = path.lstat().st_ino
                process = subprocess.Popen(["bash", str(self.deployment / "install.sh")], env=self.env,
                                           text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                           start_new_session=True)
                try:
                    try:
                        _, stderr = process.communicate(timeout=3)
                    except subprocess.TimeoutExpired:
                        self.fail("installer blocked on a nonregular login profile")
                    self.assertEqual(process.returncode, 0, stderr)
                    self.assertEqual(path.lstat().st_ino, before)
                    self.assertFalse((self.home / "missing-profile").exists())
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.communicate(timeout=3)
                    if path.is_dir() and not path.is_symlink():
                        path.rmdir()
                    else:
                        path.unlink()

    def test_installer_rejects_a_home_override_the_launcher_cannot_use(self):
        self.populate()
        alternate = self.home / "alternate-home"
        result = subprocess.run(["bash", str(self.deployment / "install.sh")],
                                env=dict(self.env, APEXAI_HOME=str(alternate)),
                                text=True, capture_output=True, timeout=25)
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn("APEXAI_HOME", result.stderr)
        self.assertFalse(alternate.exists())
        self.assertFalse(self.legacy.is_symlink())
        self.assertEqual(self.backups(), [])

    def test_installer_login_profile_promotes_canonical_command_in_path(self):
        self.run_launcher()
        (self.home / ".bash_profile").write_text("# login profile that does not source .bashrc\n")
        stale = self.root / "stale-login-bin"
        stale.mkdir()
        (stale / "grok").write_text("#!/bin/sh\nexit 73\n")
        (stale / "grok").chmod(0o755)
        canonical_bin = str(self.canonical / "bin")
        env = dict(self.env, PATH=":".join((str(stale), canonical_bin, "/usr/bin", "/bin", canonical_bin)))
        result = subprocess.run(["bash", str(self.deployment / "install.sh")], env=env,
                                text=True, capture_output=True, timeout=25)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.capture.unlink()
        result = subprocess.run(["bash", "--noprofile", "--norc", "-c",
                                 '. "$HOME/.bash_profile"; . "$HOME/.bash_profile"; '
                                 'command grok --login-profile; printf "%s" "$PATH"'],
                                env=env, text=True, capture_output=True, timeout=25)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.capture.exists(), "stale grok binary won login PATH resolution")
        self.assertEqual(self.capture.read_text().splitlines()[2:], ["--login-profile"])
        self.assertEqual(result.stdout.split(":")[0], canonical_bin)
        self.assertEqual(result.stdout.split(":").count(canonical_bin), 1)

    def test_installer_cannot_block_or_write_through_an_unexpected_lock_path(self):
        self.run_launcher()
        lock = self.canonical / ".home-compat.lock"
        for kind in ("fifo", "directory", "symlink"):
            with self.subTest(kind=kind):
                lock.unlink()
                if kind == "fifo":
                    os.mkfifo(lock)
                elif kind == "directory":
                    lock.mkdir()
                else:
                    target = self.root / "unrelated-lock-target"
                    target.write_text("untouched\n")
                    lock.symlink_to(target)
                before = lock.lstat().st_ino
                process = subprocess.Popen(["bash", str(self.deployment / "install.sh")], env=self.env,
                                           text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                           start_new_session=True)
                try:
                    try:
                        _, stderr = process.communicate(timeout=3)
                    except subprocess.TimeoutExpired:
                        self.fail("installer blocked on its second home-lock open")
                    self.assertEqual(process.returncode, 0, stderr)
                    self.assertEqual(lock.lstat().st_ino, before)
                    if kind == "symlink":
                        self.assertEqual(target.read_text(), "untouched\n")
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.communicate(timeout=3)
                    if kind == "directory":
                        lock.rmdir()
                        lock.touch()

    def test_concurrent_bashrc_permission_change_is_preserved(self):
        original = self.rc.read_bytes()
        env = self.shim("bash", 'if [[ ${1:-} == -n && ${2:-} == */.apexai-bashrc.* ]]; then\n'
                        'chmod 444 "$HOME/.bashrc"\nfi\nexec /usr/bin/bash "$@"')
        result = self.run_launcher(env=env)
        self.assertEqual(self.rc.read_bytes(), original)
        self.assertEqual(self.rc.stat().st_mode & 0o777, 0o444)
        self.assertIn("concurrent edits", result.stderr)

    def test_late_inplace_bashrc_edit_survives_in_backup_and_is_reported(self):
        original = self.rc.read_bytes()
        env = self.shim("mv", 'if [[ ${@: -1} == "$HOME/.bashrc" ]]; then\n'
                        'printf "# late user edit\\n" >> "$HOME/.bashrc"\n'
                        'fi\nexec /usr/bin/mv "$@"')
        result = self.run_launcher(env=env)
        backup, = self.home.glob(".bashrc.bk.*")
        self.assertEqual(backup.read_bytes(), original + b"# late user edit\n")
        self.assertIn("late", result.stderr)
        self.assertIn(str(backup), result.stderr)

    def test_concurrent_bashrc_edit_is_preserved_at_activation(self):
        original = self.rc.read_text()
        env = self.shim("bash", 'if [[ ${1:-} == -n && ${2:-} == */.apexai-bashrc.* ]]; then\n'
                        'printf "# concurrent user edit\\n" >> "$HOME/.bashrc"\n'
                        'fi\nexec /usr/bin/bash "$@"')
        result = self.run_launcher(env=env)
        self.assertEqual(self.rc.read_text(), original + "# concurrent user edit\n")
        self.assertIn("concurrent edits", result.stderr)
        self.assertEqual(list(self.home.glob(".apexai-bashrc.*")), [])

    def test_failed_or_noop_shell_activation_preserves_original_and_cleans_temp(self):
        self.canonical.mkdir()
        self.legacy.symlink_to(".apexai")
        original = self.rc.read_bytes()
        for code in (1, 0):
            with self.subTest(code=code):
                env = self.shim("mv", 'if [[ ${@: -1} == "$HOME/.bashrc" ]]; then exit '
                                + str(code) + '; fi\nexec /usr/bin/mv "$@"')
                result = self.run_launcher(env=env)
                self.assertEqual(self.rc.read_bytes(), original)
                self.assertEqual(list(self.home.glob(".apexai-bashrc.*")), [])
                self.assertIn("activate", result.stderr)

    def test_killed_bashrc_update_recovers_without_treating_backup_as_user_hardlink(self):
        original = self.rc.read_bytes()
        ready = self.home / "ready"
        env = self.shim("bash", 'if [[ ${1:-} == -n && ${2:-} == */.apexai-bashrc.* ]]; then\n'
                        'touch "$HOME/ready"; sleep 20\nfi\nexec /usr/bin/bash "$@"')
        process = subprocess.Popen([str(self.launcher)], env=env, stdout=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL, start_new_session=True)
        try:
            deadline = time.monotonic() + 8
            while not ready.exists() and process.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertTrue(ready.exists(), "launcher never reached the Bash activation gap")
            self.assertEqual(self.rc.stat().st_nlink, 2)
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)
            # A user edit after the crash must become part of the retry's source.
            with self.rc.open("ab") as rc:
                rc.write(b"# edit after interrupted launch\n")
            result = self.run_launcher()
            self.assertIn(b"# >>> APEXAI grok compatibility >>>", self.rc.read_bytes())
            self.assertTrue(self.rc.read_bytes().startswith(original + b"# edit after interrupted launch\n"))
            self.assertEqual(self.rc.stat().st_nlink, 1)
            backup, = self.home.glob(".bashrc.bk.*")
            self.assertEqual(backup.read_bytes(), original + b"# edit after interrupted launch\n")
            self.assertEqual(list(self.home.glob(".apexai-bashrc.*")), [])
            self.assertIn("recover", result.stderr)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)

    def test_bashrc_retargeted_to_backup_during_update_keeps_its_only_copy(self):
        original = self.rc.read_bytes()
        env = self.shim("bash", 'if [[ ${1:-} == -n && ${2:-} == */.apexai-bashrc.* ]]; then\n'
                        'for saved in "$HOME"/.bashrc.bk.*; do\n'
                        'rm "$HOME/.bashrc"; ln -s "$saved" "$HOME/.bashrc"; break\ndone\n'
                        'fi\nexec /usr/bin/bash "$@"')
        self.run_launcher(env=env)
        self.assertTrue(self.rc.is_symlink())
        self.assertTrue(self.rc.exists(), "a user's new link must not lose its target")
        self.assertEqual(self.rc.read_bytes(), original)

    def test_kill_before_backup_and_after_activation_are_recoverable_by_installer(self):
        for phase in ("before_backup", "after_activation"):
            with self.subTest(phase=phase):
                home = self.root / phase
                home.mkdir()
                rc = home / ".bashrc"
                original = b"# original shell configuration\n"
                rc.write_bytes(original)
                inode = rc.stat().st_ino
                if phase == "before_backup":
                    env = self.shim("ln", 'if [[ ${@: -1} == "$HOME/.bashrc.bk."* ]]; then\n'
                                    'touch "$HOME/ready"; sleep 20\nfi\nexec /usr/bin/ln "$@"')
                else:
                    env = self.shim("mv", 'if [[ ${@: -1} == "$HOME/.bashrc" ]]; then\n'
                                    '/usr/bin/mv "$@" || exit; touch "$HOME/ready"; sleep 20; exit 0\n'
                                    'fi\nexec /usr/bin/mv "$@"')
                env["HOME"] = str(home)
                process = subprocess.Popen([str(self.launcher)], env=env, stdout=subprocess.DEVNULL,
                                           stderr=subprocess.DEVNULL, start_new_session=True)
                try:
                    deadline = time.monotonic() + 8
                    while not (home / "ready").exists() and process.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.02)
                    self.assertTrue((home / "ready").exists(), "launcher never reached " + phase)
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait(timeout=5)
                    recovered_env = dict(self.env, HOME=str(home))
                    installed = subprocess.run(["bash", str(self.deployment / "install.sh")],
                                               env=recovered_env, text=True, capture_output=True, timeout=25)
                    self.assertEqual(installed.returncode, 0, installed.stderr)
                    self.assertEqual(rc.read_bytes().count(b"# >>> APEXAI grok compatibility >>>"), 1)
                    self.assertEqual(rc.stat().st_nlink, 1)
                    backup, = home.glob(".bashrc.bk.*")
                    self.assertEqual(backup.read_bytes(), original)
                    self.assertEqual(backup.stat().st_ino, inode)
                    self.assertEqual(list(home.glob(".apexai-bashrc.*")), [])
                    self.assertFalse((home / ".apexai/.home-compat-bashrc.pending").exists())
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait(timeout=5)

    def test_unexpected_bashrc_recovery_records_are_preserved(self):
        self.canonical.mkdir()
        record = self.canonical / ".home-compat-bashrc.pending"
        original = self.rc.read_bytes()
        for kind in ("fifo", "directory", "link", "invalid", "shared"):
            with self.subTest(kind=kind):
                if kind == "fifo":
                    os.mkfifo(record)
                elif kind == "directory":
                    record.mkdir()
                elif kind == "link":
                    record.symlink_to(self.rc)
                else:
                    record.write_bytes(b"user-owned data\n")
                    record.chmod(0o600)
                    if kind == "shared":
                        os.link(record, self.root / "shared-recovery-record")
                before = record.lstat()
                result = self.run_launcher()
                self.assertEqual(record.lstat().st_ino, before.st_ino)
                self.assertEqual(self.rc.read_bytes(), original)
                self.assertIn("Bash setup skipped", result.stderr)
                if kind == "directory":
                    record.rmdir()
                else:
                    record.unlink()

    def test_failed_or_noop_recovery_record_never_adds_a_backup_link(self):
        original = self.rc.read_bytes()
        for code in (1, 0):
            with self.subTest(code=code):
                env = self.shim("mv", 'if [[ ${@: -1} == */.home-compat-bashrc.pending ]]; then exit '
                                + str(code) + '; fi\nexec /usr/bin/mv "$@"')
                self.run_launcher(env=env)
                self.assertEqual(self.rc.read_bytes(), original)
                self.assertEqual(self.rc.stat().st_nlink, 1)
                self.assertEqual(list(self.home.glob(".bashrc.bk.*")), [])
                self.assertEqual(list(self.home.glob(".apexai-bashrc.*")), [])
                self.assertEqual(list(self.canonical.glob(".home-compat-record.*")), [])

    def test_backup_name_collision_never_overwrites_the_old_backup(self):
        self.populate()
        old = self.home / ".grok.bk.fixed-timestamp"
        old.mkdir()
        (old / "evidence").write_text("old backup\n")
        env = self.shim("date", "printf '%s\\n' 'fixed-timestamp'")
        self.run_launcher(env=env)
        self.assert_aliases()
        self.assertEqual((old / "evidence").read_text(), "old backup\n")
        fresh = [p for p in self.backups() if p != old]
        self.assertEqual(len(fresh), 1)
        self.assertTrue((fresh[0] / "config.toml").is_file())

    def test_failed_rename_and_noop_success_leave_the_legacy_home(self):
        self.populate()
        for code in (1, 0):
            with self.subTest(code=code):
                self.run_launcher(env=self.shim("mv", "exit " + str(code)))
                self.assertFalse(self.legacy.is_symlink())
                self.assertEqual((self.legacy / "config.toml").read_text(),
                                 "legacy MCP configuration\n")
                self.assertEqual(self.backups(), [])

    def test_failed_link_restores_the_real_home(self):
        self.populate()
        env = self.shim("ln", 'if [[ ${@: -1} == "$HOME/.grok" ]]; then exit 1; fi\n'
                        'exec /usr/bin/ln "$@"')
        result = self.run_launcher(env=env)
        self.assertFalse(self.legacy.is_symlink())
        self.assertEqual((self.legacy / "config.toml").read_text(), "legacy MCP configuration\n")
        self.assertEqual(self.backups(), [])
        self.assertIn("restored", result.stderr)

    def test_unexpected_path_during_failed_link_is_preserved_with_backup(self):
        self.populate()
        env = self.shim("ln", 'if [[ ${@: -1} == "$HOME/.grok" ]]; then\n'
                        'mkdir "$HOME/.grok"; printf unexpected > "$HOME/.grok/other"; exit 1\n'
                        'fi\nexec /usr/bin/ln "$@"')
        self.run_launcher(env=env)
        self.assertEqual((self.legacy / "other").read_text(), "unexpected")
        backup, = self.backups()
        self.assertEqual((backup / "config.toml").read_text(), "legacy MCP configuration\n")

    def test_lock_failure_preserves_legacy_state(self):
        self.populate()
        self.run_launcher(env=self.shim("flock", "exit 1"))
        self.assertFalse(self.legacy.is_symlink())
        self.assertEqual(self.backups(), [])

    def test_held_lock_times_out_without_mutating_legacy_state(self):
        self.populate()
        with (self.canonical / ".home-compat.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.run_launcher()
            self.assertFalse(self.legacy.is_symlink())
            self.assertEqual(self.backups(), [])

    def test_parallel_launches_and_installers_make_one_backup_and_rc_block(self):
        self.populate()
        def run(index):
            env = dict(self.env, APEXAI_TEST_CAPTURE=str(self.root / ("capture-" + str(index))))
            command = ["bash", str(self.deployment / "install.sh")] if index % 4 == 0 else [str(self.launcher)]
            return subprocess.run(command, env=env, text=True, capture_output=True, timeout=25)
        with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
            results = list(pool.map(run, range(12)))
        for result in results:
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_aliases()
        self.assertEqual(len(self.backups()), 1)
        self.assertEqual(self.rc.read_bytes().count(b"# >>> APEXAI grok compatibility >>>"), 1)

    def test_rc_modes_user_bytes_and_backup_are_preserved(self):
        original = b"# custom config without final newline"
        self.rc.write_bytes(original)
        self.rc.chmod(0o640)
        self.run_launcher()
        self.assertTrue(self.rc.read_bytes().startswith(original + b"\n"))
        self.assertEqual(self.rc.stat().st_mode & 0o777, 0o640)
        backup, = self.home.glob(".bashrc.bk.*")
        self.assertEqual(backup.read_bytes(), original)
        self.assertEqual(backup.stat().st_mode & 0o777, 0o640)

    def test_readonly_rc_is_untouched_and_launcher_still_runs(self):
        original = self.rc.read_bytes()
        self.rc.chmod(0o444)
        self.run_launcher()
        self.assertEqual(self.rc.read_bytes(), original)
        self.assertEqual(self.rc.stat().st_mode & 0o777, 0o444)
        self.assert_aliases()
        result = subprocess.run(["bash", str(self.deployment / "install.sh")], env=self.env,
                                text=True, capture_output=True, timeout=25)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.rc.read_bytes(), original)

    def test_valid_rc_symlink_keeps_the_symlink_and_updates_owned_target(self):
        target = self.home / "real-bashrc"
        self.rc.rename(target)
        self.rc.symlink_to(target.name)
        self.run_launcher()
        self.assertTrue(self.rc.is_symlink())
        self.assertEqual(os.readlink(self.rc), target.name)
        self.assertIn(b"# >>> APEXAI grok compatibility >>>", target.read_bytes())

    def test_nonregular_dangling_and_hardlinked_rc_are_preserved(self):
        for kind in ("directory", "dangling", "hardlink"):
            with self.subTest(kind=kind):
                if self.rc.exists() or self.rc.is_symlink():
                    self.rc.unlink()
                if kind == "directory":
                    self.rc.mkdir()
                elif kind == "dangling":
                    self.rc.symlink_to("absent-shell-config")
                else:
                    self.rc.write_text("original shell configuration\n")
                    os.link(self.rc, self.home / "hardlink-rc")
                before = self.rc.lstat()
                self.run_launcher()
                self.assertEqual(self.rc.lstat().st_ino, before.st_ino)
                if kind == "directory":
                    self.rc.rmdir()

    def test_conflicting_command_file_is_preserved_without_aliasing_to_it(self):
        (self.canonical / "bin").mkdir(parents=True)
        command = self.canonical / "bin/apexai"
        command.write_text("#!/bin/sh\nexit 91\n")
        command.chmod(0o755)
        original = self.rc.read_bytes()
        result = self.run_launcher()
        self.assertFalse(command.is_symlink())
        self.assertEqual(self.rc.read_bytes(), original)
        self.assertIn("preserving", result.stderr)

    def test_shell_alias_and_path_route_stale_grok_names_to_fleet_wrapper(self):
        self.rc.write_text(
            "# ApexAI CLI\nexport PATH=\"$HOME/.apexai/bin:$PATH\"\n"
            "grok() { printf stale-function; }\n"
            "alias grok='printf stale-alias'\n"
        )
        self.run_launcher()
        result = subprocess.run(["bash", "--noprofile", "--rcfile", str(self.rc), "-ic",
                                 'grok --via-alias "two words"'], env=self.env,
                                text=True, capture_output=True, timeout=25)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.capture.read_text().splitlines()[2:], ["--via-alias", "two words"])
        result = subprocess.run(["bash", "--noprofile", "--norc", "-c",
                                 '. "$HOME/.bashrc"; . "$HOME/.bashrc"; '
                                 'command grok --via-path; printf "%s" "$PATH"'],
                                env=self.env, text=True, capture_output=True, timeout=25)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.capture.read_text().splitlines()[2:], ["--via-path"])
        self.assertEqual(result.stdout.split(":").count(str(self.canonical / "bin")), 1)

    def test_disabled_token_refresh_never_runs_and_keeps_inherited_token(self):
        directory = self.shared / "apex-cse"
        directory.mkdir()
        helper = directory / "refresh-aiq-token.sh"
        helper.write_text(
            "#!/usr/bin/env bash\n"
            'touch "$HOME/refresh-invoked"\n'
            "printf '%s\\n' unexpected-refreshed-token\n"
        )
        helper.chmod(0o755)
        token_capture = self.root / "token-capture"
        with (self.deployment / "bin/apexai").open("a") as stream:
            stream.write('printf "%s" "${AIQ_ACCESS_TOKEN:-}" > "$APEXAI_TEST_TOKEN_CAPTURE"\n')
        env = dict(self.env, AIQ_ACCESS_TOKEN="inherited-token-fixture",
                   APEXAI_TEST_TOKEN_CAPTURE=str(token_capture))
        process = subprocess.Popen([str(self.launcher), "--version"], env=env,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                   text=True, start_new_session=True)
        try:
            try:
                stdout, stderr = process.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                self.fail("disabled AIQ refresh must not delay startup")
            self.assertEqual(process.returncode, 0, stderr)
            self.assertFalse((self.home / "refresh-invoked").exists(),
                             "disabled AIQ refresh helper was invoked")
            self.assertEqual(token_capture.read_text(), "inherited-token-fixture")
            self.assertTrue(self.legacy.is_symlink())
            self.assertNotIn("inherited-token-fixture", stdout + stderr)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.communicate(timeout=5)

    def test_signal_rollback_and_kill_recovery(self):
        for sig in (signal.SIGTERM, signal.SIGKILL):
            with self.subTest(signal=sig):
                home = self.root / ("signal-home-" + str(sig))
                (home / ".grok").mkdir(parents=True)
                (home / ".grok/state").write_text("recoverable legacy state\n")
                ready = home / "ready"
                env = self.shim("ln", 'if [[ ${@: -1} == "$HOME/.grok" ]]; then\n'
                                'touch "$HOME/ready"; sleep 20; exit 1\n'
                                'fi\nexec /usr/bin/ln "$@"')
                env["HOME"] = str(home)
                process = subprocess.Popen([str(self.launcher)], env=env, stdout=subprocess.DEVNULL,
                                           stderr=subprocess.DEVNULL, start_new_session=True)
                try:
                    deadline = time.monotonic() + 8
                    while not ready.exists() and process.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.02)
                    self.assertTrue(ready.exists(), "launcher never reached the migration gap")
                    os.killpg(process.pid, sig)
                    process.wait(timeout=5)
                    if sig == signal.SIGTERM:
                        # The main Bash process and its locked helper receive
                        # the signal together; wait for the helper's EXIT trap.
                        deadline = time.monotonic() + 3
                        while not (home / ".grok/state").exists() and time.monotonic() < deadline:
                            time.sleep(0.02)
                        self.assertEqual((home / ".grok/state").read_text(), "recoverable legacy state\n")
                    else:
                        backup, = home.glob(".grok.bk.*")
                        self.assertEqual((backup / "state").read_text(), "recoverable legacy state\n")
                    recovered_env = dict(self.env, HOME=str(home))
                    self.run_launcher(env=recovered_env)
                    self.assertEqual((home / ".grok").resolve(), (home / ".apexai").resolve())
                    self.assertEqual(len(list(home.glob(".grok.bk.*"))), 1)
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait(timeout=5)


if __name__ == "__main__":
    unittest.main(verbosity=2)
