# APEXAI Git attribution

Future APEXAI-assisted commits use:

```text
Co-authored-by: APEX <noreply@redacted.invalid.com>
```

A disposable-repository run on 2026-10-13 reproduced
`Co-authored-by: Grok <grok@x.ai>` in the deployed harness. The model
authored that trailer; the workspace commit operation passes the message
through, and the decoded built-in prompts contained no Git attribution
instruction. The existing fleet rule already specified the APEX identity.

The `apex-deploy` feature supplies an explicit Git attribution instruction
through built-in prompt composition. The fleet shell forwards the feature
to the agent crate. Primary, subagent, apply-patch, and compact prompts carry
the same identity. Stock builds keep their existing behavior. Initial
full/custom prompt rendering preserves the caller's prompt; sessions that
switch to the built-in compact prompt receive the APEX instruction.
Other co-authors are retained; the APEX trailer is included once. Existing
commit history is preserved.

Validation covers built-in and custom prompt rendering with and without the
deployment feature, then actual harness-authored commits in temporary homes
and repositories. The candidate and deployed binary must each produce the
exact trailer without being told the identity in the test's user prompt.
The release uses Rust 1.94.1 and the existing offline build checkout, retains
the previous binary for rollback, and replaces only the live binary. Live
managed configuration, installer, launcher, rules, and bundled skills remain
under their existing owners. Beads issue `apex-1r8.14` records deployment
provenance and verification evidence.
