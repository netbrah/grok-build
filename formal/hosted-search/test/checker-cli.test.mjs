// r6 nit 1: the CLI must judge a trace when reached through a symlink (macOS /tmp ->
// /private/tmp). The old main-module guard compared import.meta.url (real path) with
// argv[1] (path as typed), skipped the CLI block, and exited 0 with no output.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, symlinkSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const pkg = join(dirname(fileURLToPath(import.meta.url)), '..');
const BAD = '{"wire":"responses","mode":"server","deferred":[],"body":{"tools":[{"type":"tool_search"}]}}\n';
const GOOD = '{"wire":"responses","mode":"server","deferred":[],"body":{"tools":[]}}\n';

function withLinks(fn) {
  const d = mkdtempSync(join(tmpdir(), 'formal-cli-'));
  try {
    symlinkSync(pkg, join(d, 'pkg'), 'dir'); // the checker through a symlinked directory
    symlinkSync(join(pkg, 'checker', 'check-trace.mjs'), join(d, 'check-trace.mjs')); // and as a symlinked file
    writeFileSync(join(d, 'bad.real.jsonl'), BAD);
    symlinkSync(join(d, 'bad.real.jsonl'), join(d, 'bad.jsonl'));
    writeFileSync(join(d, 'good.jsonl'), GOOD);
    fn(d);
  } finally { rmSync(d, { recursive: true, force: true }); }
}
const run = (script, trace) => spawnSync(process.execPath, [script, trace], { encoding: 'utf8' });

test('checker CLI through a symlink: a bad trace exits nonzero and prints FAIL', () => withLinks((d) => {
  for (const script of [join(d, 'pkg', 'checker', 'check-trace.mjs'), join(d, 'check-trace.mjs')]) {
    const r = run(script, join(d, 'bad.jsonl'));
    assert.notEqual(r.status, 0, `${script}: exit ${r.status}, stdout ${JSON.stringify(r.stdout)}`);
    assert.match(r.stdout, /^FAIL /m);
    assert.match(r.stdout, /U2\.ExactlyOneDeclaration/);
  }
}));
test('checker CLI through a symlink: a good trace prints PASS and exits 0', () => withLinks((d) => {
  const r = run(join(d, 'pkg', 'checker', 'check-trace.mjs'), join(d, 'good.jsonl'));
  assert.equal(r.status, 0);
  assert.match(r.stdout, /^PASS /m);
}));
