import { build } from 'esbuild';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { chmodSync, copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const dist = resolve(root, 'dist');
const repository = resolve(root, '../../../..');
const sourceCommit = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: repository, encoding: 'utf8' }).trim();
function assertCleanSource() {
  execFileSync('git', ['diff', '--quiet', 'HEAD', '--', 'deploy/apexai/langsmith'], { cwd: repository });
  const untracked = execFileSync('git', ['ls-files', '--others', '--exclude-standard', '--', 'deploy/apexai/langsmith'],
    { cwd: repository, encoding: 'utf8' }).trim();
  if (untracked || execFileSync('git', ['rev-parse', 'HEAD'], { cwd: repository, encoding: 'utf8' }).trim() !== sourceCommit)
    throw new Error('Uncommitted or changing hook build source');
}
assertCleanSource();
const packageVersion = JSON.parse(readFileSync(resolve(root, 'package.json'), 'utf8')).version;
mkdirSync(resolve(dist, 'bin'), { recursive: true });
const result = await build({ entryPoints: [resolve(root, 'src/cli.ts')],
  bundle: true, platform: 'node', target: 'node22', format: 'esm',
  outfile: resolve(dist, 'hook-engine.mjs'), metafile: true,
  banner: { js: 'import { createRequire as __createRequire } from "node:module"; const require = __createRequire(import.meta.url);' },
});
const bun = resolve(root, 'node_modules/@oven/bun-linux-x64-baseline/bin/bun');
const version = execFileSync(bun, ['--version'], { encoding: 'utf8' }).trim();
if (version !== '1.3.2') throw new Error('Unexpected Bun compiler version');
execFileSync(bun, ['build', '--compile', '--target=bun-linux-x64-baseline', '--define', 'LS_COMPILED_BINARY=true',
  '--outfile', resolve(dist, 'bin/langsmith-grok'), resolve(dist, 'hook-engine.mjs')],
  { cwd: root, stdio: 'inherit' });
chmodSync(resolve(dist, 'bin/langsmith-grok'), 0o755);
copyFileSync(resolve(root, '../hook.sh'), resolve(dist, 'hook.sh'));
chmodSync(resolve(dist, 'hook.sh'), 0o755);
copyFileSync(resolve(root, 'vendor/plugins-base/LICENSE'), resolve(dist, 'ENGINE-LICENSE'));
copyFileSync(resolve(root, 'vendor/bun/LICENSE.md'), resolve(dist, 'BUN-LICENSE.md'));
const packages = new Map();
for (const input of Object.keys(result.metafile.inputs)) {
  if (!input.includes('node_modules')) continue;
  let path = dirname(resolve(root, input));
  while (path.startsWith(root)) {
    try {
      const manifest = JSON.parse(readFileSync(resolve(path, 'package.json'), 'utf8'));
      if (manifest.name && manifest.version) {
        if (!packages.has(manifest.name)) {
          let license = '';
          for (const file of ['LICENSE', 'LICENSE.md', 'LICENSE.txt', 'license', 'COPYING']) {
            try { license = readFileSync(resolve(path, file), 'utf8'); break; } catch {}
          }
          packages.set(manifest.name, { name: manifest.name, version: manifest.version, license: manifest.license, text: license });
        }
        break;
      }
    } catch {}
    path = dirname(path);
  }
}
writeFileSync(resolve(dist, 'THIRD-PARTY-NOTICES.txt'), [...packages.values()]
  .map(item => `${item.name} ${item.version} (${item.license ?? 'see package license'})\n${item.text}\n`).join('\n'));
const digest = path => createHash('sha256').update(readFileSync(resolve(dist, path))).digest('hex');
const artifacts = ['bin/langsmith-grok', 'hook.sh', 'hook-engine.mjs', 'ENGINE-LICENSE', 'BUN-LICENSE.md', 'THIRD-PARTY-NOTICES.txt'];
assertCleanSource();
const manifest = { version: packageVersion, integration: 'grok', compiler: `Bun ${version}`, target: 'bun-linux-x64-baseline',
  upstream_engine_version: '0.6.2', upstream_engine_commit: 'd55ede3ed4d01b9ad6a8a3f20c4f405374a5b18f',
  archive_sha256: '309b74c722722655f18217d6cbf7c9bb3854e4ef240112bbe88ef5533969e976',
  source_commit: sourceCommit,
  built_at: new Date().toISOString(), artifacts: Object.fromEntries(artifacts.map(path => [path, digest(path)])) };
writeFileSync(resolve(dist, 'build-provenance.json'), JSON.stringify(manifest, null, 2) + '\n');
writeFileSync(resolve(dist, 'SHA256SUMS'), [...artifacts, 'build-provenance.json'].map(path => `${digest(path)}  ${path}\n`).join(''));
process.stdout.write(JSON.stringify({ version: manifest.version, target: manifest.target, binary_sha256: manifest.artifacts['bin/langsmith-grok'] }) + '\n');
