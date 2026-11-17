# Spectre retirement — 2026-11-17

The shared `/u/redacted.invalid/tools/spectre/spectre` command now launches the current ApexAI at `/x/eng/apex/apexai/apexai.sh`. Existing `~/.spectre/bin/spectre` links to that shared command pick up the change on their next launch. Use `apexai` for new invocations.

Source `edb3bc0d7e8f0659f78ff5ccf252c3f6b62e894f` is preserved on Bitbucket branch `apex-1r8-apexai-fleet-hydration`. The [release record](../deploy/apexai/releases/20261117-spectre-retirement.json) records the exact artifacts, verification and outstanding mirror publication.

## Installation and behavior

The canonical NFS installer installs ApexAI and retains the Spectre command in both `~/.apexai/bin` and `${SPECTRE_HOME:-$HOME/.spectre}/bin`:

```bash
bash /u/redacted.invalid/tools/spectre/release/install.sh
apexai --help
```

The compatibility launcher directly executes ApexAI, preserving arguments, process identity and exit status. It disables inherited shell tracing. An unavailable shared ApexAI launcher reports a clear error and exits 127.

Use the normal ApexAI credentials, including `APEX_LLM_PROXY_KEY`. The old `SPECTRE_LLM_PROXY_KEY` is not substituted. Existing Spectre settings, sessions and native binary are retained; the compatibility command does not load or migrate the old Qwen configuration. The installer preserves conflicting personal commands and reports a failure instead of replacing them.

`release/spectre` and `release/ontap-spectre` contain the same compatibility launcher. The installer continues to require the shared NFS deployment; this release does not add a standalone or macOS distribution.

## Verification

Six behavioral regression tests failed against the old artifacts and passed against the replacement under each real toolchain: Bash 4.2.53/coreutils 8.13 and Bash 5.1.8/coreutils 8.32. Four shell syntax checks and `git diff --check` passed. Independent review found no issues and passed eight additional boundary checks.

Candidate acceptance passed six checks. Post-publication acceptance passed eight: an installation, two native `--help` launches through the installed aliases, and a rejection of a Spectre-only key under each toolchain. Disposable Spectre settings and session data were preserved. The actual installed ApexAI native binary was used with fixture credentials and optional components/key validation disabled; interactive model and remote MCP sessions were not exercised.

The older utilities were tested on the current host. ApexAI's existing GLIBC 2.34 requirement still applies. Its native binary, launcher, home helper and installer were hash-verified through publication; tracing remains paused.

## Publication and remaining mirror work

The NFS publisher verified unchanged live hashes, ownership and modes under `/x/eng/apex/apexai/.deploy-apexai.lock`. It atomically replaced the shared launcher first, staged the two distribution aliases, and replaced the installer last. All published commands retain UID 201733, GID 30 and mode 0750. Acceptance completed before the publication lock was released.

The Artifactory mirror at `https://generic.repo.eng.redacted.invalid.com/user/redacted.invalid/spectre/release/` still contains the previous artifacts. Public GET/hash checks confirmed that state. No active publishing credential was available; the commented disabled npm token was not used, and no upload was attempted.

After an active publishing credential is configured, recheck the recorded old remote hashes, upload the immutable `spectre` and `ontap-spectre` wrappers followed by `install.sh`, and GET/hash-match each result through `http://svc-proxy.cls.eng.redacted.invalid.com:3128`. The existing workspace tasks snippet already invokes `ontap-spectre`. Retired Qwen settings/defaults do not need republication. Do not advertise the mirror as updated until its bytes match this release.

## Rollback and evidence

Immutable artifacts are retained at `/x/eng/apex/build/apexai-releases/20261117T195658Z-spectre-retirement-edb3bc0d7e8f-5y8_r08u`. The previous installer is in `/u/redacted.invalid/tools/spectre/release.bak.20261117T193521Z-retirement`; the previous shared launcher is retained privately with the operational receipts at `/u/redacted.invalid/.apexai/operations/spectre-retirement-20261117-h0gyt5e6`.

For rollback, acquire the same publication lock and verify that live hashes still match this release. Atomically restore the previous installer and then the previous shared launcher with their recorded ownership/modes. Remove only the two new distribution aliases, after checking their hashes. Retain both releases and all existing user data. This restores the retired Qwen launch behavior.

Beads remained unavailable because its external Dolt server at `127.0.0.1:3308` refused connections. Safe operational receipt digests are in the release record; no separate tracker or ad hoc memory file was created.
