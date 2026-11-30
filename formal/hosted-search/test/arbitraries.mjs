import fc from 'fast-check';
const name = fc.stringMatching(/^[a-z][a-z0-9_]{0,11}$/);
export const tool = fc.record({
  name, description: fc.string({ maxLength: 20 }), deferred: fc.boolean(), strict: fc.boolean(),
  parameters: fc.constant({ type: 'object', properties: {} }),
});
export const tools = fc.uniqueArray(tool, { selector: (t) => t.name, maxLength: 6 });
// F2: MCP servers as the session connects them. Server segments carry a '-' (legal in
// MCP server names, tool_name.rs is_mcp_name_segment) so `<server>__<tool>` never equals a
// generated builtin function name. Servers with zero tools cover "zero MCP members".
const member = fc.record({ name, description: fc.string({ maxLength: 20 }), parameters: fc.constant({ type: 'object', properties: {} }) });
export const mcp = fc.uniqueArray(
  fc.record({ server: fc.stringMatching(/^s-[a-z0-9]{1,6}$/), tools: fc.uniqueArray(member, { selector: (m) => m.name, maxLength: 4 }) }),
  { selector: (s) => s.server, maxLength: 3 });
export const dialect = fc.constantFrom('codex', 'xai', 'other');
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
