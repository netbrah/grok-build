import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { TestContext } from 'node:test';
import { chmodSync, chownSync, existsSync, linkSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, rmSync, symlinkSync, utimesSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { join } from 'node:path';
import { tryAcquireFileLock, withFileLock } from '../vendor/plugins-base/src/storage/index.js';
import { FILE_LOCK_DIRECTORY_SUFFIX, FILE_LOCK_LEGACY_DIRECTORY_SUFFIX } from '../vendor/plugins-base/src/storage/constants.js';
import { PRIVATE_ARTIFACT_RETENTION_MS, prunePrivateArtifacts } from '../src/cleanup.js';
import { hash } from '../src/state.js';

const now = Math.floor(Date.now() / 1000) * 1000;
function fixture(t: TestContext): string {
  const root = mkdtempSync(join(tmpdir(), 'grok-cleanup-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}
function artifact(root: string, directory: string, label: string,
  options: { age?: number; mode?: number; filename?: string } = {}): string {
  const folder = join(root, directory);
  mkdirSync(folder, { recursive: true, mode: 0o700 });
  const path = join(folder, options.filename ?? hash(label) + '.json');
  writeFileSync(path, '{"fixture":true}', { mode: 0o600 });
  chmodSync(path, options.mode ?? 0o600);
  const when = (now - (options.age ?? PRIVATE_ARTIFACT_RETENTION_MS + 1000)) / 1000;
  utimesSync(path, when, when);
  return path;
}

test('only direct private artifacts expire after seven days of both read and write inactivity', async t => {
  const root = fixture(t);
  const expired: string[] = [];
  const kept: string[] = [];
  for (const directory of ['adapter-state', 'subagent-lineage', 'finalizations', 'status']) {
    expired.push(artifact(root, directory, 'expired'));
    kept.push(artifact(root, directory, 'in-flight', { age: 6 * 60 * 60 * 1000 }));
    kept.push(artifact(root, directory, 'boundary', { age: PRIVATE_ARTIFACT_RETENTION_MS }));
    kept.push(artifact(root, directory, 'future', { age: -1000 }));
    const readRecently = artifact(root, directory, 'read-recently');
    utimesSync(readRecently, now / 1000, (now - PRIVATE_ARTIFACT_RETENTION_MS - 1000) / 1000);
    kept.push(readRecently);
  }
  for (const directory of ['capture', 'reconstruction', 'dist/bin', 'adapter-state/nested']) {
    kept.push(artifact(root, directory, 'outside-cleanup-scope'));
  }
  await prunePrivateArtifacts(root, now);
  for (const path of expired) assert.equal(existsSync(path), false, path);
  for (const path of kept) assert.equal(existsSync(path), true, path);
});

test('unexpected names, public files, symlinks, hard links, and nonregular entries remain untouched', async t => {
  const root = fixture(t);
  const kept = [artifact(root, 'status', 'public', { mode: 0o644 }),
    artifact(root, 'status', 'group-readable', { mode: 0o640 }),
    artifact(root, 'status', 'notes', { filename: 'notes.json' }),
    artifact(root, 'status', 'upper', { filename: hash('upper').toUpperCase() + '.json' }),
    artifact(root, 'status', 'temporary', { filename: hash('temporary') + '.json.tmp' })];
  const target = artifact(root, 'protected', 'target');
  const symbolic = join(root, 'status', hash('symlink') + '.json');
  symlinkSync(target, symbolic);
  const hard = artifact(root, 'status', 'hard');
  const alias = join(root, 'protected', 'hard-alias.json');
  linkSync(hard, alias);
  const directory = join(root, 'status', hash('directory') + '.json');
  mkdirSync(directory, { mode: 0o700 });
  await prunePrivateArtifacts(root, now);
  for (const path of [...kept, target, symbolic, hard, alias, directory]) assert.equal(existsSync(path), true, path);
  assert.equal(lstatSync(symbolic).isSymbolicLink(), true);
  assert.equal(lstatSync(hard).nlink, 2);
  assert.equal(lstatSync(kept[0]).mode & 0o777, 0o644);
});

test('nonprivate roots and existing folders fail validation without permission repair', async t => {
  for (const name of ['root', 'adapter-state', 'subagent-lineage', 'finalizations', 'status']) {
    const root = fixture(t);
    const file = artifact(root, name === 'root' ? 'status' : name, 'expired');
    const directory = name === 'root' ? root : join(root, name);
    chmodSync(directory, 0o755);
    await assert.rejects(prunePrivateArtifacts(root, now), /non-private-directory/);
    assert.equal(existsSync(file), true);
    assert.equal(lstatSync(directory).mode & 0o777, 0o755);
  }
  const root = fixture(t);
  const target = artifact(root, 'protected', 'symlink-target');
  const linked = join(root, 'finalizations');
  symlinkSync(join(root, 'protected'), linked);
  await assert.rejects(prunePrivateArtifacts(root, now), /unsafe-directory/);
  assert.equal(existsSync(target), true);
  assert.equal(lstatSync(linked).isSymbolicLink(), true);
});

test('busy state and lineage writers are skipped while unrelated expired status is pruned', { timeout: 5000 }, async t => {
  const root = fixture(t);
  for (const directory of ['adapter-state', 'subagent-lineage']) {
    const state = artifact(root, directory, 'busy');
    const status = artifact(root, 'status', 'expired');
    await withFileLock(state, async () => {
      await prunePrivateArtifacts(root, now);
      assert.equal(existsSync(state), true);
      assert.equal(existsSync(status), false);
    });
    await prunePrivateArtifacts(root, now);
    assert.equal(existsSync(state), false);
  }
});

test('state rewritten while cleanup waits is rechecked after acquiring the writer lock', async t => {
  const root = fixture(t);
  const state = artifact(root, 'adapter-state', 'rewritten');
  const lock = await tryAcquireFileLock(state);
  assert.ok(lock);
  try {
    const pruning = prunePrivateArtifacts(root, now);
    writeFileSync(state, '{"fixture":"updated"}', { mode: 0o600 });
    await lock.release();
    await pruning;
    assert.equal(existsSync(state), true);
  } finally { await lock.release(); }
});

test('unsafe or unexpected writer-lock paths are skipped without permissions repair', async t => {
  const root = fixture(t);
  const kept: string[] = [];
  for (const mode of [0o755, 0o500]) {
    const path = artifact(root, 'adapter-state', `lock-${mode}`);
    const directory = path + FILE_LOCK_DIRECTORY_SUFFIX;
    mkdirSync(directory, { mode: 0o700 });
    chmodSync(directory, mode);
    kept.push(path);
  }
  const linked = artifact(root, 'adapter-state', 'linked-lock');
  const target = join(root, 'protected-lock');
  mkdirSync(target, { mode: 0o700 });
  symlinkSync(target, linked + FILE_LOCK_DIRECTORY_SUFFIX);
  kept.push(linked);
  const publicClaim = artifact(root, 'adapter-state', 'public-claim');
  const claim = artifact(root, 'adapter-state/' + hash('public-claim') + '.json' + FILE_LOCK_DIRECTORY_SUFFIX,
    'claim', { filename: '00000000-0000-4000-8000-000000000000.json', mode: 0o644 });
  kept.push(publicClaim, claim);
  const unexpected = artifact(root, 'adapter-state', 'unexpected-claim');
  kept.push(unexpected, artifact(root, 'adapter-state/' + hash('unexpected-claim') + '.json' + FILE_LOCK_DIRECTORY_SUFFIX,
    'unexpected', { filename: 'unexpected.json' }));
  const legacy = artifact(root, 'adapter-state', 'legacy-lock');
  mkdirSync(legacy + FILE_LOCK_LEGACY_DIRECTORY_SUFFIX, { mode: 0o700 });
  kept.push(legacy);
  await prunePrivateArtifacts(root, now);
  for (const path of kept) assert.equal(existsSync(path), true, path);
  for (const mode of [0o755, 0o500]) {
    assert.equal(lstatSync(join(root, 'adapter-state', hash(`lock-${mode}`) + '.json') + FILE_LOCK_DIRECTORY_SUFFIX).mode & 0o777, mode);
  }
  assert.equal(lstatSync(linked + FILE_LOCK_DIRECTORY_SUFFIX).isSymbolicLink(), true);
  assert.equal(lstatSync(claim).mode & 0o777, 0o644);
});

test('missing folders stay missing and a user-home root is rejected before filesystem access', async t => {
  const root = fixture(t);
  const missing = join(root, 'missing');
  await prunePrivateArtifacts(missing, now);
  await prunePrivateArtifacts(root, now);
  assert.equal(existsSync(missing), false);
  assert.deepEqual(readdirSync(root), []);
  await assert.rejects(prunePrivateArtifacts(homedir(), now), /unsafe-cleanup-root/);
});

test('foreign-owned private JSON is excluded', { skip: process.getuid?.() !== 0 }, async t => {
  const root = fixture(t);
  const path = artifact(root, 'status', 'foreign-owned');
  chownSync(path, 1, 1);
  await prunePrivateArtifacts(root, now);
  assert.equal(existsSync(path), true);
  assert.equal(lstatSync(path).uid, 1);
});
