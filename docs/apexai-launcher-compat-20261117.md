# ApexAI launcher compatibility repair — 2026-11-17

Source `0379fd675e9e96fc62aefb695ebe79b4db491216` is remotely preserved on `apex-1r8-apexai-fleet-hydration` and published to `/x/eng/apex/apexai`. Existing `~/.apexai/bin/apexai` links into that shared installation pick up the repair on their next launch. Verify with `apexai --help`, then launch normally.

## Reproduced causes and repair

- `cannot resolve ... safely; preserving .../.grok`: the home dependency scan used `readlink -z`, unavailable in coreutils 8.13. The scan now uses ordinary `readlink` with a sentinel that preserves trailing newlines and propagates genuine read failures.
- Silent exit status 2 with configured tokens: the optional bootstrap reader used `mapfile -d`, which requires Bash 4.4. It now reads bounded NUL-delimited frames with Bash 4.2-compatible `read -d` and validates the complete frame before importing any exports. Both optional bootstrap calls are guarded so their failures cannot terminate the launcher.

The helper retains its reverse-link dependency checks, 40-hop bound, locking, recovery, and non-destructive backups. The smoke test's tracing assertion now matches the existing November 11 pause.

## Verification

- Offline Python suite: 132 tests run, 131 passed, one existing foreign-UID fixture skipped because it requires root.
- Launcher/installer smoke test passed with each real toolchain: Bash 4.2.53/coreutils 8.13 and Bash 5.1.8/coreutils 8.32.
- Six shell syntax checks and `git diff --check` passed. Independent review found no issues and passed ten focused checks using the real older tools.
- Eight native `--help` checks passed: first migration and repeat launch under each toolchain, before and after publication. Disposable legacy homes and personal shell configuration were preserved; repeat launch created no extra backup or managed block.

Native acceptance used disposable homes, a no-op credential decoder, a dummy proxy key, and disabled optional components/key probes. It exercised the installed native binary without an interactive model or remote MCP session. Older utilities were tested on the current host; this does not establish compatibility with an older operating system. The native binary's existing GLIBC 2.34 requirement still applies.

## Publication and rollback

The publisher verified the pushed source tip and unchanged live hashes under `/x/eng/apex/apexai/.deploy-apexai.lock`, then atomically replaced `home-compat.sh` before `apexai.sh`. It preserved UID 201733, GID 30, and modes 0640/0750. Immutable source artifacts and rollback backups are retained at the paths recorded in the [release record](../deploy/apexai/releases/20261117-launcher-compat.json).

Native source remains `2608af2eaf4d742ac60d5f3a71dd00114e0ccc90`. The native binary, managed configuration, and paused tracing handler were hash-verified through publication. No real user home was modified by verification.

For rollback, acquire the same publication lock, check that both live script hashes still match this release, and atomically restore the archived launcher followed by the archived helper with the recorded ownership/modes. Check their prior hashes and retain both releases. This restores the prior launcher compatibility defects; use rollback only for a verified regression.

## Tracking

Beads was unavailable because its external Dolt server at `127.0.0.1:3308` was down and no `dolt` executable was available to start it. Verification and publication receipts are retained privately under `/u/redacted.invalid/.apexai/operations/launcher-compat-20261117-2c262e36bda2`; the release record contains their SHA-256 digests. No separate task tracker or ad hoc memory file was created.
