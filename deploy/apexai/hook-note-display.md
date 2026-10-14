# Expandable hook notes

APEXAI hook `systemMessage` output is display-only. A multiline note should be
readable after the assistant's response without consuming the conversation
viewport until the operator opens it. Existing `Stop` hook delivery already
provides that position; the runtime does not defer or reorder other hooks.

The parser retains up to 10,000 Unicode characters for display notes. This is
independent of the 256-character policy-reason limit and the model-feedback
limit. Longer notes retain the existing explicit clipping notice.

The pager uses the first nonblank line as a collapsed header with the existing
platform-safe disclosure glyph. A note with nonblank detail can be selected
and folded through normal scrollback controls. Expansion wraps the retained
detail; collapse restores one header row. Notes keep independent headers when
adjacent. Single-line or empty notes, verdict rows, and recaps retain their
existing behavior. Minimal mode commits the collapsed header, while its full
transcript renders the retained note expanded.

Verification covers extraction and Unicode clipping, policy-cap preservation,
header width and whitespace, retained body and fold cycles, notification order,
and minimal-mode defaults. A disposable PTY drives a real `Stop` command hook,
checks answer-before-note ordering and both disclosure states, then sends a
second turn and inspects all mock inference requests for absence of note text.

The owned source surfaces are the hook parser/constants, pager session-event
renderer and tests, minimal commit behavior and tests, PTY scenario, and hook
guide. No tool arguments, outputs, policy decisions, model history, or hook
scheduling changes are part of the feature. Tracking and execution evidence
live in `apex-1r8.21`.

Build and verification use the existing warm source clone and target with
`cargo +1.94.1`, `--release --offline --locked`, and
`--features xai-grok-shell/apex-deploy`. Cargo processes run sequentially.
The fleet promotion replaces only the verified binary; the launcher, installer,
home helper, managed configuration, and disabled AIQ startup refresh remain
hash-checked. The release archive holds the prior binary, source hashes, test
logs, review, and a rollback that refuses unexpected live drift.
