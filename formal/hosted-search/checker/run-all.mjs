// Every trace in checker/traces must PASS; every mutant must FAIL with the
// rule named on its first line ("// expect FAIL <rule>"), or with exactly that rule
// ("// expect ONLY <rule>").
import { readdirSync, readFileSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { checkTrace } from './check-trace.mjs';
const here = dirname(fileURLToPath(import.meta.url));
let bad = 0;
for (const f of readdirSync(join(here, 'traces')).sort()) {
  const v = checkTrace(readFileSync(join(here, 'traces', f), 'utf8'));
  const ok = v.length === 0; if (!ok) bad++;
  console.log(`${ok ? 'PASS' : 'FAIL'} traces/${f}${ok ? '' : ' ' + v.map((x) => x.rule).join(',')}`);
}
for (const f of readdirSync(join(here, 'mutants')).sort()) {
  const text = readFileSync(join(here, 'mutants', f), 'utf8');
  // "expect FAIL <rule>": <rule> must fire. "expect ONLY <rule>": <rule> and nothing else.
  const [, how, want] = /expect (FAIL|ONLY) (\S+)/.exec(text) || [];
  const rules = new Set(checkTrace(text).map((x) => x.rule));
  const ok = rules.has(want) && (how !== 'ONLY' || rules.size === 1); if (!ok) bad++;
  console.log(`${ok ? 'KILLED' : 'SURVIVED'} mutants/${f} want=${want} got=${[...rules].join(',') || 'none'}`);
}
process.exit(bad ? 1 : 0);
