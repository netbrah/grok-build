import { lstatSync, readdirSync, unlinkSync } from 'node:fs';
import type { Stats } from 'node:fs';
import { homedir } from 'node:os';
import { join, resolve } from 'node:path';
import { FileLockTimeoutError, withFileLock } from '../vendor/plugins-base/src/storage/index.js';
import { FILE_LOCK_DIRECTORY_SUFFIX, FILE_LOCK_LEGACY_DIRECTORY_SUFFIX } from '../vendor/plugins-base/src/storage/constants.js';
import { privateDirectory } from './security.js';

export const PRIVATE_ARTIFACT_RETENTION_MS = 7 * 24 * 60 * 60 * 1000;
const SHA256_JSON = /^[a-f0-9]{64}\.json$/;
const CLAIM_JSON = /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}\.json$/;

function existingStat(path: string): Stats | undefined {
  try { return lstatSync(path); }
  catch (error) {
    if (error instanceof Error && 'code' in error && error.code === 'ENOENT') return undefined;
    throw error;
  }
}
function existingPrivateDirectory(path: string): string | undefined {
  return existingStat(path) ? privateDirectory(path) : undefined;
}
function privateFile(stat: Stats): boolean {
  return stat.isFile() && !stat.isSymbolicLink() && stat.uid === process.getuid?.()
    && (stat.mode & 0o077) === 0 && stat.nlink === 1;
}
function inactive(stat: Stats, cutoff: number): boolean {
  return privateFile(stat) && Math.max(stat.mtimeMs, stat.atimeMs) < cutoff;
}
function safeWriterLock(path: string): boolean {
  if (existingStat(path + FILE_LOCK_LEGACY_DIRECTORY_SUFFIX)) return false;
  const directory = path + FILE_LOCK_DIRECTORY_SUFFIX;
  const stat = existingStat(directory);
  if (!stat) return true;
  // Lock acquisition must not repair an existing claim directory.
  if (!stat.isDirectory() || stat.isSymbolicLink() || stat.uid !== process.getuid?.()
      || (stat.mode & 0o7777) !== 0o700) return false;
  privateDirectory(directory);
  return readdirSync(directory).every(name => {
    if (!CLAIM_JSON.test(name)) return false;
    const claim = existingStat(join(directory, name));
    return claim !== undefined && privateFile(claim);
  });
}

export async function prunePrivateArtifacts(root: string, now = Date.now()): Promise<void> {
  if (!Number.isFinite(now)) throw new RangeError('invalid-cleanup-time');
  const absolute = resolve(root);
  if (absolute === resolve(homedir())) throw new Error('unsafe-cleanup-root');
  if (!existingPrivateDirectory(absolute)) return;
  const directories = ['adapter-state', 'subagent-lineage', 'finalizations', 'status'].flatMap(name => {
    const path = existingPrivateDirectory(join(absolute, name));
    return path ? [{ name, path }] : [];
  });
  const cutoff = now - PRIVATE_ARTIFACT_RETENTION_MS;
  for (const directory of directories) {
    for (const name of readdirSync(directory.path)) {
      if (!SHA256_JSON.test(name)) continue;
      const path = join(directory.path, name);
      const stat = existingStat(path);
      if (!stat || !inactive(stat, cutoff)) continue;
      const remove = async (): Promise<void> => {
        if (!existingPrivateDirectory(absolute) || !existingPrivateDirectory(directory.path)) return;
        // Recheck age and privacy after waiting for a state writer.
        const current = existingStat(path);
        if (current && inactive(current, cutoff)) unlinkSync(path);
      };
      if (directory.name !== 'adapter-state' && directory.name !== 'subagent-lineage') await remove();
      else if (safeWriterLock(path)) {
        try { await withFileLock(path, remove, { timeoutMs: 100 }); }
        catch (error) { if (!(error instanceof FileLockTimeoutError)) throw error; }
      }
    }
  }
}
