#!/usr/bin/env node
// Usage: node checker/check-trace.mjs <trace.jsonl>
// Each line: {wire, mode?, deferred?, dialect?, bridge_catalog?, body}
//          | {kind:"u2-pair", client, server, deferred?, dialect?, bridge_catalog?}
//          | {kind:"u2-identity", body_text, baseline_text}. Lines starting with // are comments.
// Prints PASS or FAIL with every violation; exit 0 on PASS, 1 on FAIL.
import { readFileSync, realpathSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { checkLine } from '../lib/contracts.mjs';

export function checkTrace(text) {
  const out = [];
  text.split('\n').forEach((raw, n) => {
    const s = raw.trim();
    if (!s || s.startsWith('//')) return;
    for (const x of checkLine(JSON.parse(s))) out.push({ line: n + 1, ...x });
  });
  return out;
}

// Main-module guard on real paths, both sides. Node resolves import.meta.url through
// symlinks but argv[1] keeps the path as typed, so a symlinked path (macOS /tmp ->
// /private/tmp) used to skip this block and exit 0 silently (r6 nit 1).
const isMain = () => {
  try { return !!process.argv[1] && realpathSync(fileURLToPath(import.meta.url)) === realpathSync(process.argv[1]); }
  catch { return false; }
};
if (isMain()) {
  const f = process.argv[2];
  const viol = checkTrace(readFileSync(f, 'utf8'));
  if (viol.length === 0) { console.log(`PASS ${f}`); process.exit(0); }
  console.log(`FAIL ${f}`);
  for (const x of viol) console.log(`  line ${x.line} ${x.rule} ${x.at}: ${x.detail ?? ''}`);
  process.exit(1);
}
