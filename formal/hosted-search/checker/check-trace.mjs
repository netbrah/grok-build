#!/usr/bin/env node
// Usage: node checker/check-trace.mjs <trace.jsonl>
// Each line: {wire, mode?, deferred?, body} | {kind:"u2-pair", client, server, deferred?}
//          | {kind:"u2-identity", body_text, baseline_text}. Lines starting with // are comments.
// Prints PASS or FAIL with every violation; exit 0 on PASS, 1 on FAIL.
import { readFileSync } from 'node:fs';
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

if (import.meta.url === `file://${process.argv[1]}`) {
  const f = process.argv[2];
  const viol = checkTrace(readFileSync(f, 'utf8'));
  if (viol.length === 0) { console.log(`PASS ${f}`); process.exit(0); }
  console.log(`FAIL ${f}`);
  for (const x of viol) console.log(`  line ${x.line} ${x.rule} ${x.at}: ${x.detail ?? ''}`);
  process.exit(1);
}
