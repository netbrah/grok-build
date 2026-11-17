# ApexAI Linux source and deployment handoff

**2026-11-17 Spectre retirement:** Source `edb3bc0d7e8f0659f78ff5ccf252c3f6b62e894f` is preserved on the Linux shipping branch and published to `/u/redacted.invalid/tools/spectre/spectre` and its NFS installer. Existing shared Spectre commands now execute the current ApexAI. Eight post-publication checks passed with real Bash 4.2 and 5.1 using disposable homes and native `--help`. The Artifactory mirror still awaits an active publishing credential. See [the retirement guide](spectre-retirement-20261117.md) and [release record](../deploy/apexai/releases/20261117-spectre-retirement.json).

**2026-11-17 update:** The launcher compatibility repair from `0379fd675e9e96fc62aefb695ebe79b4db491216` is published to the shared NFS launcher and home helper. Real Bash 4.2.53/coreutils 8.13 and Bash 5.1.8/coreutils 8.32 passed native `--help` checks on first migration and repeat launch before and after publication. Native compiled source remains `2608af2e`; tracing remains paused. See [the compatibility guide](apexai-launcher-compat-20261117.md) and [release record](../deploy/apexai/releases/20261117-launcher-compat.json). The older snapshots below retain their original scope and dates.

**2026-11-11 update:** Fleet trace emission is paused. New launches and shared readable hooks are disabled; Mastra, Clangd and Pyrefly exporters are disabled through merged GitOps changes, and the operator-revoked old tracing token is rejected with HTTP 403. Native deployed source remains `2608af2e`; the tested `8030f1e1` reduction candidate is frozen but not selected. See [the pause guide](langsmith-tracing-pause-20261111.md) and [current pause/release record](../deploy/apexai/releases/20261111-tracing-pause.json). The detailed 2026-11-10 inventory below is historical, not the latest branch tip.

Verified snapshot: **2026-11-10 UTC**. This document covers the Linux fleet harness, its launcher and managed configuration, the standalone LangSmith hook engine, and the passive Cognee dependencies. The machine-readable release record is [`deploy/apexai/releases/20261110-linux.json`](../deploy/apexai/releases/20261110-linux.json).

## Source authority

- Repository: `https://bitbucket.ngage.redacted.invalid.com/scm/apex/grok-build.git`.
- Linux shipping branch: **`apex-1r8-apexai-fleet-hydration`**. Keep this branch separate from upstream and other platform branches.
- Source compiled into the deployed native and LangSmith binaries: **`2608af2eaf4d742ac60d5f3a71dd00114e0ccc90`**.
- `SOURCE_REV`: `c4ea71cfdbcdb21e32e41bc25a0043d7d4836714`. This identifies the imported upstream monorepo revision, not the Linux fork commit or deployed binary.
- Later documentation and release-record commits do not change the compiled binary's identity. Compare the current branch tip, the release record's `source_commit`, and the artifact's build provenance separately.
- Use direct Git against Bitbucket. GitHub Enterprise integration is not the source-control interface for these repositories.

The historical reconciliation merge `72e67daaa1f12cab37f1d52b7def4ea44f8c24e9` preserves parents `9584d7bf826eddc000175b7b2624b601bb619055` and `074cecab5c6b5eaf16403c4f904e1598536c4a8d`. Both harness clones contain that merge and the deployed source commit.

## Checkout and worktree inventory

The two harness roots are **independent clones**, not linked worktrees. At inventory, both were on the shipping branch at `2608af2eaf4d`.

| Path | Purpose and disposition |
| --- | --- |
| `/x/eng/ai_engineering/APEX/grok-build` | Canonical source clone. Keep on the Linux shipping branch and fast-forward only after verifying its pushed tip. |
| `/x/eng/apex/build/apexai-src-1f23dac8` | Approved build clone. Both deployed binaries were built here. Keep source aligned with the canonical clone; build artifacts remain outside Git. |
| `/u/redacted.invalid/.apexai/operations/langsmith-correlation/native-request-worktree` | Detached experiment at `23902da93cc25ba91ba25a5b72f5e512d037d164`. Preserve, but do not use for the next fleet build. |
| `/x/eng/ai_engineering/APEX/cognee-rs` | External passive server source at `b78eb3819317e81360f044b5a6a198f68b1724b8`. |
| `/x/eng/ai_engineering/APEX/cognee-integrations` | External passive helper source at `72350c0cf82fb176bb8ab7e41bbfa1b5a5cf8083`. |
| `/opt/apex_tracking/worktrees/cognee-integrations/codex-project-memory-native-plugin` | Unrelated dirty Codex integration experiment, branch `feature/codex-project-memory-native-plugin`, inventory HEAD `5396569b4fa45406c75c18b95b116c0bb53fe98d`. Leave its tracked edits and untracked files untouched. |
| `/x/eng/ai_engineering/APEX/mastra-search` | Separate service repository, not a harness build input. |
| `/u/redacted.invalid/.apexai/operations/langsmith-correlation/mastra-worktree` | Clean service correlation worktree at `f8ff2185472b21465985f1095a66d62dba5af89d`. This commit is included in freshly fetched remote `master` at `93b9f6f873c3aeff401f3debe0a9801d65f1136c`. |
| `/x/eng/apex/apexai` | Live deployment folder, not a Git source checkout. After final remote verification, write `LINUX_SOURCE_HANDOFF.md` here with the verified branch tip and source/artifact map. |
| `/x/eng/apex/build/apexai-fleet-1f23dac8-target` | Generated native build output/cache, not a source checkout. |
| `/x/eng/apex/build/apexai-releases` | Immutable native artifacts and provenance, not a source checkout. |
| `/x/eng/ai_engineering/APEX/grok` | Plans/reconnaissance folder, not the canonical Git repository. |
| `/x/eng/ai_engineering/APEX/langsmith-intel` | Extracted supplied archive; the adapted production engine is vendored in `grok-build`. |

This is an inventory of the relevant harness and integration paths, not every repository under APEX.

The detached native experiment has 11 modified tracked files. Nine exactly match the deployed source. Its `notification.rs` and `updates.rs` match committed ancestor `f2d54fd69f8d265a606b3d601cb6457df5ab9339`; they predate the durable response-usage fix. All its changes are therefore already preserved in shipping history. Merging those older two files would remove the deployed response evidence and regression tests.

The local `feat/first-class-responses-catalog` branch was at `e67a10e00971a37d713344936049c7a038565a29`; freshly fetched remote catalog was `01b152a4fea1455853f2f968f973f79db4d24d95`, and remote `main` was `37949780c144e37df692e3d669051a21fec24f20`. The local catalog tip is an ancestor of both shipping source and remote catalog, so it contains no missing local-only source. The newer remote catalog and `main` were not merged. These are separate references, not automatic merge targets; refresh and assess ancestry before using them.

Local `build.env.sh`, build logs/PID files, `test-welcome.log`, and catalog backup files are deliberately ignored rather than committed or deleted. Existing ignored caches remain untouched. Credentials, decoded credential DAT content, kubeconfigs, private transcripts, evaluator answers, and raw operational evidence do not belong in the shipping branch. Operational LangSmith evaluation/proof scripts under `/u/redacted.invalid/.apexai/operations` are historical operator tooling, not inputs to the fleet binary; their private artifacts remain outside this source closure.

## External passive Cognee source closure

The deployed passive release depends on two owning repositories. Their required commits were local-only before this audit; both are now preserved on **`apexai-linux-passive-20261110`** in Bitbucket. Their remote `main` branches were left unchanged.

| Repository | Pinned source | Remote main at publication |
| --- | --- | --- |
| `https://bitbucket.ngage.redacted.invalid.com/scm/apex/cognee-rs.git` | `b78eb3819317e81360f044b5a6a198f68b1724b8` | `49ad48ee486782c04f65d08db05b10efd04906c2` |
| `https://bitbucket.ngage.redacted.invalid.com/scm/apex/cognee-integrations.git` | `72350c0cf82fb176bb8ab7e41bbfa1b5a5cf8083` | `4a42e0422d82d8335e698466d2d524b0f22948b3` |

The server fixes are `fdae48e9213cd33bda951d8a464b1b0ce6e79609` and `b78eb3819317e81360f044b5a6a198f68b1724b8`: bounded SQLite query limits, complete session details, and verified-owner normalization. The helper fixes are `e322a3acb0f7cfeff7bf86eab5fc0a0b24e5eda0` and `72350c0cf82fb176bb8ab7e41bbfa1b5a5cf8083`: bounded startup, preservation of verified live writers, and safe retry of stable events.

The runtime helper comes from **`cognee-integrations/integrations/apex/scripts`**, staged into the selected release's `scripts/` directory. `grok-build/deploy/apexai/cognee/ops/ensure-managed-server.py` is a mirror, not the runtime owner. The mirror and owning supervisor source were verified byte-identical, SHA-256 `64fc06736ff5ae549251f4f3747a72699a41c6a0ce10f1f0f6a0799dba913b80`.

Keep these repositories external and commit-pinned. The Grok recall fork is selected only for a recognized base-script digest; an external helper upgrade requires renewed compatibility tests and a coherent new release.

## Deployed artifacts and source match

| Artifact | Immutable release | SHA-256 / platform requirement |
| --- | --- | --- |
| Native `grok 1.0.24 (2608af2eaf4d)` | `/x/eng/apex/build/apexai-releases/20261110T102609Z-response-mcp-2608af2eaf4d-vkdn5pdi/apexai` | `719e421985848410d2dfff1d7fdc49cb3858470245f033f1b490a86e6071fc54`; GLIBC 2.34; no RPATH/RUNPATH |
| Standalone LangSmith engine `0.1.1` | `/x/eng/apex/fleet/extensions/langsmith-grok/releases/0.1.1-g2608af2eaf4d-20261110T102202Z-lid24gvw` | `1910cb09fa995cb614406f115bdbef69a19a6701ef0c5539ab5fa9dcc4f3d29d`; Bun Linux x64 baseline; GLIBC 2.25 |
| Passive Cognee HTTP server | `/x/eng/apex/fleet/extensions/cognee/releases/0.2.0-http.b78eb3819317.72350c0cf82f-20261110T075640Z-557954ba1b11` | `4ae8bd2c83555e7d7a668d820777f7546fcdf214a76524653415f5d266993dd7`; GLIBC 2.34 |

Fresh audit verified installed artifact digests and all nine published public source files against committed `2608af2eaf4d` bytes: `apexai.sh`, `home-compat.sh`, `managed_config.toml`, both LangSmith shell files, and the four Cognee hook/adapter files. Their individual digests are in the release record. The controlled test `bootstrap.sh` is intentionally a different fixture wrapper; it is not the live launcher source.

LangSmith copies its verified executable and handler into private `/var/tmp/apex-langsmith-grok-${UID}` generations. Developer machines need no Node or Bun installation. **Cognee uses the selected shared immutable executable by default**, with per-user data under `/var/tmp/apex-cognee-${UID}` and a privately copied reserved hook manifest at `~/.apexai/hooks/cognee.json`. Do not claim that Cognee's executable is copied per user. A verified older healthy writer can remain running across a selected release upgrade without replacing its key or store.

Older fleet and catalog plans describe earlier home handling. Current `home-compat.sh` and its tests govern the `.grok` compatibility link to `.apexai`, including preserving conflicting paths and recoverable backups.

## Linux patch obligations for future upstream merges

| Behavior to retain or deliberately reimplement | Source and regression coverage |
| --- | --- |
| APEX proxy credentials and baked fleet identity/catalog under `apex-deploy`; unrelated CODEX keys cannot override the APEX key | Per-crate fleet defaults/catalog and generator tests; [`apex-proxy-key-fix.md`](apex-proxy-key-fix.md) and [`apex-catalog-refresh.md`](apex-catalog-refresh.md) provide historical context. |
| Thirty-minute default no-byte idle timeout; preserve explicit model/remote overrides and the existing minimum | `crates/codegen/xai-grok-shell/src/agent/mvp_agent/{mod.rs,subagent_spawn.rs,tests.rs}`. |
| Private LangSmith authentication uses `LANGSMITH_API_KEY` independently of native session credentials; other exporter/native guards stay intact | `crates/codegen/xai-grok-otel/src/{langsmith.rs,provider.rs,otlp.rs}` and `langsmith_tests.rs` / `provider_tests.rs`. Preserve private endpoint validation, header isolation, and non-redirecting HTTP behavior. |
| Native MCP request causality survives adapters and transports | `xai-grok-otel/src/trace_context.rs`, `xai-grok-mcp/src/servers.rs` / `servers_tests.rs`, shell turn handling, workspace MCP, and `crates/common/xai-computer-hub-mcp-adapter/src/{bridge.rs,transport.rs}`. |
| Durable `ResponseCompleted` evidence contains actual model, elapsed time, token usage and native reported cost without provider request payloads | Shell `src/extensions/notification.rs` and `src/session/acp_session_impl/updates.rs`, including response-usage tests; latest fix is `2608af2eaf4d`. |
| All 15 Grok hook events, truthful parent/attempt identity, durable terminal evidence, and unknown rather than fabricated cost/completion | `deploy/apexai/langsmith/engine/src` and its offline tests. Stop gates are provisional, not completion records. |
| Bundled standalone engine, integrity checks, private copies, last-good recovery, bounded fail-open hooks and bootstrap | `deploy/apexai/langsmith/{langsmith.sh,hook.sh}`, `engine/scripts/build.mjs`, launcher, and managed config; Python hydration/optional-hook fixtures. |
| Zero-touch, non-destructive home migration and credential import; preserve argv, personal configuration, and unrelated hooks | `deploy/apexai/{apexai.sh,home-compat.sh,install.sh}` and launcher/home compatibility fixtures. |
| Retired Spectre commands execute ApexAI with unchanged arguments/status; the compatibility installer uses the canonical ApexAI installer and preserves personal commands/data | `deploy/apexai/{spectre-compat.sh,spectre-install.sh}` and `tests/spectre_compat_test.py`. |
| Passive Cognee only: bounded startup, preserve live writers/keys/stores, safe manifest copying, compaction-gated recall | `deploy/apexai/cognee`, its fixture tests, and the two pinned external repositories. Keep `cognee` / `cognee-rs` MCPs and manual memory skills disabled. |
| Preserve language servers, `fleet-skills`, and the remaining managed fleet configuration | `deploy/apexai/managed_config.toml`, structured config contract, and runtime parser tests on a separately approved candidate. |

The final shipping sequence after the history merge is `e6cbc62ebda177defac3c0445eb04d5f073609a1` (private hook repair/live writer preservation), `23902da93cc25ba91ba25a5b72f5e512d037d164` (private native identity/header isolation), `f2d54fd69f8d265a606b3d601cb6457df5ab9339` (native MCP causality/readable usage), and `2608af2eaf4d742ac60d5f3a71dd00114e0ccc90` (durable response usage and deferred shell expansion). Use behavior plus regression coverage to decide **keep, rework, or drop** each change; commit titles alone are not a merge strategy.

## Build inputs and reproducibility

The native release used Rust/Cargo **1.94.1**, `x86_64-unknown-linux-gnu`, a clean `env -i` environment, a locked offline release build, and `xai-grok-shell/apex-deploy`:

```sh
cargo +1.94.1 build --release --locked --offline \
  -p xai-grok-pager-bin --features xai-grok-shell/apex-deploy
```

The repository toolchain file pins **1.94.0**, so a plain `cargo` invocation is not the recorded release compiler. The output is `target/release/xai-grok-pager`, shipped as `apexai`. The command requires the approved build host's Cargo cache/unpacked vendor tree, protocol compiler/DotSlash resources, and existing build settings; it is not a claim that an empty machine can build offline. [`deploy/apexai/cargo-vendor-config.toml`](../deploy/apexai/cargo-vendor-config.toml) records the build-only source map. Preserve checksums and compiler/resource versions when recreating those external build inputs. Avoid sourcing unreviewed local `build.env.sh` files or committing their values.

The LangSmith source, adapted shared engine, package lock, build script, notices and licenses are versioned under `deploy/apexai/langsmith/engine`. `vendor/plugins-base/PROVENANCE.json` identifies upstream `@langchain/plugins-base` **0.6.2**, commit `d55ede3ed4d01b9ad6a8a3f20c4f405374a5b18f`, original file digests, and the two metadata-contract adaptations for `grok`. Bun **1.3.2** is a pinned compiler package with retained license/provenance, not in-tree Bun runtime source.

On the build host, use Node 22 and the frozen pnpm lock through the internal npm registry; run `pnpm run check`, `pnpm run test`, then `pnpm run build`. The build rejects dirty engine source and writes `dist/build-provenance.json`, `SHA256SUMS`, the binary, JavaScript bundle, handler and notices. Commit source before building a final runtime release. `dist/`, compiler binaries, dependency installs, build targets and release executables are generated artifacts, not Git source.

Native build provenance SHA-256 is `4b2eabcf79d473d3c6ffea05785086408b94282c84eefddc9625b97501498b5e`; LangSmith build provenance SHA-256 is `7cb01196796fd116158bb63827b5f3f3ac92282848de106ff86c9e2d0ae823e4`.

## Verification and current limits

Fresh source-control verification used credential-free disposable homes and fixture executables, not production harness launches:

- Python: **122 passed, one skipped** across LangSmith fleet/hydrator, passive Cognee, hook-copy, optional-hook, and home compatibility tests.
- Node 22.23.2: type check passed; **110 tests passed, one skipped** across `engine/tests/*.test.ts`. This does **not** include the complete vendored upstream test corpus.
- Both skips require root for foreign-owner fixtures; those suites do not elevate. The separate Cognee hook-copy foreign-owner fixture passed using its disposable-path permission mechanism.
- Launcher/installer fixture test, six shell syntax checks, and the structured 19-server managed-config contract passed.
- Python test network attempts: zero. Adapter tests forbid `fetch`. No real harness/model sessions, production service starts, package installs, full Rust rebuilds or fleet rollouts were performed for this documentation/source-preservation change.
- `config_test.sh` defaults to the live binary and includes runtime inspection/MCP doctor calls. Only its structured Python contract was rerun here; its runtime section was not invoked. Use a separately approved candidate for future runtime validation.

The deployed release retains prior native/build and controlled trace evidence; a new documentation commit is not a new runtime test. Historical readback proved one exact native/readable/Mastra correlation with three durable response records. The original failed launches and collectors remain failed; this is not proof that every fleet session or evaluation target is healthy. Native tracing remains available; session metrics were not enabled fleet-wide by this source-control change.

Existing service warnings remain independent blockers: the recorded fresh `fleet-skills` MCP initialization failed before an HTTP response, and this chat has also reported a `cognee` handshake warning despite the published managed policy disabling that MCP name. Their underlying causes are not established by this audit. Configured does not mean currently connected. No cold Cognee capacity or full ONTAP evaluation correctness is claimed. Mastra/service changes remain owned by their own repositories and deploy through Argo CD; this handoff does not replace GitOps with live cluster edits.

Historical hook measurements were 75 managed samples with median **261 ms**, p95 **360 ms**, max **563 ms**. Those measure the synchronous LangSmith path, not detached network delivery, finalization, a full turn, or combined Cognee work. The handler's three-second, managed command's four-second, and native hook's five-second deadlines are separate bounds, not a total-turn timeout.

Operator-only receipts are under `/u/redacted.invalid/.apexai/operations`; their filenames and digests are listed in the release record. Preserve old sealed evidence. `FLEET_COGNEE_PASSIVE_FOLLOWUP_20261110-ac6b6b20.md` corrects earlier blanket private-binary-copy and cold-capacity statements; use that correction alongside the original immutable handoff.

## Future upstream integration and release checklist

1. Record fresh Bitbucket heads, both checkout HEADs, worktree status, the selected release digests, and `SOURCE_REV`. Preserve unrelated dirty work. Fetch the explicitly approved upstream/catalog revision; treat remote `main` as a reference, not an automatic shipping target.
2. Create a new integration branch/worktree from the verified Linux shipping tip. Preserve `apex-1r8-apexai-fleet-hydration` and the deployed source commit. Do not build from the superseded detached native experiment or rewrite existing branch history.
3. Compare merge bases and review the patch obligations above. Resolve each behavior with its tests; avoid blanket `ours`/`theirs` or blindly copying generated manifests. Root `Cargo.toml` is generated/read-only; use the upstream generation process or per-crate changes.
4. Keep Linux-specific `/proc`, GNU `timeout`, baseline Bun, NFS deployment and host-local runtime behavior isolated from other platforms. Revalidate external Cognee helper/server pins together; do not silently rebuild from moving `main` branches or revive manual memory MCP/skills.
5. Run focused affected Rust tests, the offline hook/launcher/home/config suites, and the engine type/tests. Test adverse input, missing keys, redirection/header isolation, interrupted hydration, symlink/hardlink/ownership conflicts, concurrent launches, unknown usage/cost, and provisional versus durable completion.
6. Commit scoped source with exactly one `Co-authored-by: APEX <noreply@redacted.invalid.com>` trailer. Push the approved Linux source commit normally to Bitbucket and verify its remote tip; preserve every required external dependency commit remotely too. Source preservation must precede production publication. Keep credentials/private evidence/generated files out of staging.
7. Build fresh immutable candidates from that exact remotely preserved source with recorded compilers/resources. Verify binary, bundle, helper and source hashes, licenses, GLIBC compatibility, and RPATH/RUNPATH. Perform separately approved controlled end-to-end trace and MCP checks; resolve or explicitly retain service blockers before claiming readiness.
8. Publish through the established immutable-release/atomic-selection process only after remote source verification, with matching launcher/config and an unchanged-state preflight. Retain backups and previous releases for rollback and already-running sessions. Never overwrite an existing release or restart a verified writer just to match a selector.
9. Commit any subsequent tracked release-record/handoff changes in a scoped documentation-only commit with the same single APEX trailer, preserving the actual compiled-source identity. Push that commit normally and verify the final remote tip, then fast-forward the canonical/build clones only. Write the local folder handoff and **harness memory**, not Cognee memory, after final verification. A branch tip alone never establishes which binary is deployed.

For discovery, `git -C <clone> worktree list --porcelain`, `git -C <clone> branch -vv`, and `git -C <clone> ls-remote origin refs/heads/apex-1r8-apexai-fleet-hydration` reveal the live source state. After the documentation commit is pushed and verified, record its final tip in the local handoff and harness memory. This immutable runtime snapshot retains `2608af2eaf4d` as its build source.
