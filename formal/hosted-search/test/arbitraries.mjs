import fc from 'fast-check';
const name = fc.stringMatching(/^[a-z][a-z0-9_]{0,11}$/);
export const tool = fc.record({
  name, description: fc.string({ maxLength: 20 }), deferred: fc.boolean(), strict: fc.boolean(),
  parameters: fc.constant({ type: 'object', properties: {} }),
});
export const tools = fc.uniqueArray(tool, { selector: (t) => t.name, maxLength: 6 });
export const hosted = fc.subarray([{ type: 'web_search' }, { type: 'image_generation' }]);
export const shapes = fc.array(fc.constantFrom('text', 'search', 'search2', 'search_inj', 'search_eager'), { minLength: 1, maxLength: 5 });
// u4 ops: a turn on the current wire, a switch, or a compaction at a cut selector
export const ops = fc.array(
  fc.oneof(
    fc.record({ op: fc.constant('turn'), search: fc.boolean(), inj: fc.boolean() }),
    fc.record({ op: fc.constant('switch') }),
    fc.record({ op: fc.constant('compact'), cut: fc.nat(20), remote: fc.boolean() }),
  ),
  { minLength: 1, maxLength: 10 },
);
