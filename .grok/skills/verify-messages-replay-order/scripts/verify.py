#!/usr/bin/env python3
"""Run the bounded Messages replay contract and retain per-command receipts."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[4]
TARGET = Path("/Users/redacted.invalid/hts-ship-native-target")
EVIDENCE = Path("/Users/redacted.invalid/Projects/upstream/grok/plans/items/ship-gemini-merge/.scratch/regex-search/replay-order-contract")
SOURCE = ROOT / "crates/codegen/xai-grok-sampler/src/stream/messages.rs"
PREFIX = "stream::messages::tests::replay_order_contract::"
MIN_FREE = 8 * 1024**3
PROFILE = {
    "SDKROOT": "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX26.1.sdk",
    "GROK_SHELL_BUNDLE_RG_PATH": "/Users/redacted.invalid/.homebrew/bin/rg",
    "CARGO_HOME": "/Users/redacted.invalid/.cargo",
    "RUSTUP_HOME": "/Users/redacted.invalid/.rustup",
    "CARGO_TARGET_DIR": str(TARGET),
    "CARGO_BUILD_JOBS": "4",
    "CARGO_INCREMENTAL": "0",
    "RUST_MIN_STACK": "67108864",
}
FINDINGS = [
    ("p1_all_protected_blocks", "P1; F-A/F-D"),
    ("p1_omitted_thinking", "P1; F-D"),
    ("p2_client_interleaving", "P2; F-C"),
    ("p2_all_anchor_order", "P2; full contract"),
    ("p3_text_order", "P3; F-B"),
    ("p3_all_block_order", "P3; full contract"),
    ("full_contract_exhaustive", "P1/P2/P3; exhaustive findings"),
]


def digest(data):
    return hashlib.sha256(data).hexdigest()


def git(*args):
    return subprocess.check_output(["git", "-C", str(ROOT), *args])


def fingerprint():
    return digest(git("rev-parse", "HEAD") + git("status", "--porcelain")
                  + digest(git("diff")).encode())


def wait_for_builds():
    command = "pgrep -fl 'cargo|rustc' | grep -v -E 'sem|weave-mcp'"
    while True:
        listed = subprocess.run(command, shell=True, capture_output=True, text=True).stdout
        busy = []
        for row in listed.splitlines():
            fields = row.split(maxsplit=1)
            if not fields:
                continue
            pid = fields[0]
            if not pid.isdigit():
                continue
            name = subprocess.run(["ps", "-p", pid, "-o", "comm="],
                                  capture_output=True, text=True).stdout.strip()
            if Path(name).name in ("cargo", "rustc"):
                busy.append(pid)
        if not busy:
            return
        print("WAIT sibling-build pids=" + ",".join(busy), flush=True)
        time.sleep(5)


def stop_owned(process):
    if process.poll() is None:
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=1)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()


def run_cargo(label, selector, receipts, records, ignored=False, unlock=False):
    wait_for_builds()
    free = shutil.disk_usage(ROOT).free
    if free < MIN_FREE:
        raise RuntimeError("disk-guard: below 8 GiB before own Cargo launch")
    command = ["cargo", "test", "--release", "--offline", "-p", "xai-grok-sampler", "--lib"]
    if not unlock:
        command.append("--locked")
    command.extend([selector, "--", "--test-threads=1", "--nocapture"])
    if ignored:
        command.extend(["--ignored", "--exact"])
    log = receipts / (label + ".log")
    before = fingerprint()
    started = time.monotonic()
    process = None
    minimum = free
    try:
        with log.open("wb") as output:
            process = subprocess.Popen(command, cwd=ROOT, env={**os.environ, **PROFILE},
                                       stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
            while process.poll() is None:
                minimum = min(minimum, shutil.disk_usage(ROOT).free)
                if minimum < MIN_FREE:
                    stop_owned(process)
                    raise RuntimeError("disk-guard: stopped only own Cargo process group below 8 GiB")
                time.sleep(0.25)
        text = log.read_text()
        record = {"label": label, "command": command, "returncode": process.returncode,
                  "seconds": round(time.monotonic() - started, 3), "minimum_free_bytes": minimum,
                  "tree_before": before, "tree_after": fingerprint(), "log": str(log),
                  "log_sha256": digest(log.read_bytes())}
        records.append(record)
        print(f"CHECK {label} rc={process.returncode} seconds={record['seconds']} log={log}", flush=True)
        return process.returncode, text
    finally:
        if process is not None:
            stop_owned(process)


def require_pass(label, result):
    code, text = result
    if code != 0 or "test result: ok." not in text or "0 passed;" in text:
        raise RuntimeError(label + ": guard failed or no test ran")


def require_counterexample(label, result):
    code, text = result
    if code != 101 or "PROPERTY_COUNTEREXAMPLE" not in text or "test result: FAILED." not in text:
        raise RuntimeError(label + ": expected a behavioral property failure, not a setup error")


def checks(receipts, records, unlock=False):
    require_pass("guards", run_cargo("guards", PREFIX, receipts, records, unlock=unlock))
    for name, finding in FINDINGS:
        result = run_cargo(name, PREFIX + name, receipts, records, ignored=True)
        if result[0] == 0:
            require_pass(name, result)
            print("FINDING_RESOLVED " + finding + "; review coverage and move its test into the guards", flush=True)
        else:
            require_counterexample(name, result)
            print("FINDING " + finding, flush=True)


def replace_once(source, old, new):
    if source.count(old) != 1:
        raise RuntimeError("mutation no longer matches current source; re-ground it before proceeding")
    return source.replace(old, new, 1)


def hoist(source):
    for old, new in [
        ("        // Signed thinking must keep its position relative to server search blocks.\n"
         "        let mut items: Vec<ConversationItem> = Vec::new();",
         "        let mut assistant_reasoning: Vec<rs::ReasoningItem> = Vec::new();\n"
         "        let mut discovery_items: Vec<ConversationItem> = Vec::new();"),
        ("items.push(ConversationItem::Reasoning(rs::ReasoningItem {",
         "assistant_reasoning.push(rs::ReasoningItem {"),
        ("                                        status: None,\n                                    }.into()));",
         "                                        status: None,\n                                    });"),
        ("items.push(ConversationItem::Discovery { item });",
         "discovery_items.push(ConversationItem::Discovery { item });"),
        ("        items.push(assistant_item);",
         "        let mut items: Vec<ConversationItem> = assistant_reasoning.into_iter()\n"
         "            .map(|r| ConversationItem::Reasoning(r.into())).collect();\n"
         "        items.extend(discovery_items);\n"
         "        items.push(assistant_item);"),
    ]:
        source = replace_once(source, old, new)
    return source


def corrupt_signature(source):
    return replace_once(source, "                                        Some(state.signature)",
                        '                                        Some(format!("{}-counterfactual", state.signature))')


def mutation(label, transform, expected, receipts, records, restores):
    original = SOURCE.read_bytes()
    changed = transform(original.decode()).encode()
    snapshot = receipts / (label + "-messages.rs.before")
    snapshot.write_bytes(original)
    snapshot.chmod(0o600)
    subprocess.run(["python3", "/Users/redacted.invalid/Projects/apex-disk-reorg/staging/tools/estate_gate.py",
                    str(SOURCE), "--operation", "edit"], check=True)
    SOURCE.write_bytes(changed)
    try:
        for test, must_fail in expected:
            result = run_cargo(label + "-" + test, PREFIX + test, receipts, records)
            if must_fail:
                require_counterexample(label + "-" + test, result)
            else:
                require_pass(label + "-" + test, result)
    finally:
        if SOURCE.read_bytes() != changed:
            raise RuntimeError("concurrent source edit: refusing to overwrite it; original snapshot=" + str(snapshot))
        SOURCE.write_bytes(original)
        restored = SOURCE.read_bytes()
        if restored != original or digest(restored) != digest(original):
            raise RuntimeError("source restoration failed its byte/hash check")
        restores.append({"mutation": label, "before_sha256": digest(original),
                         "mutant_sha256": digest(changed), "after_sha256": digest(restored),
                         "snapshot": str(snapshot)})
        print("RESTORED " + label + " sha256=" + digest(restored), flush=True)


def prove(receipts, records, restores):
    mutation("pre-fix-hoist", hoist,
             [("p1_signed_thinking_bytes", False), ("p2_captured_order", True), ("p3_canonical_order", True)],
             receipts, records, restores)
    mutation("signature-corruption", corrupt_signature,
             [("p1_signed_thinking_bytes", True), ("p3_canonical_order", True)],
             receipts, records, restores)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prove", action="store_true", help="temporarily test and hash-restore two real-code mutants")
    parser.add_argument("--update-lock", action="store_true", help="allow the initial dev-dependency lockfile update")
    args = parser.parse_args()
    receipts = EVIDENCE / (time.strftime("%Y%m%dT%H%M%SZ", time.gmtime()) + f"-{os.getpid()}")
    receipts.mkdir(parents=True, mode=0o700)
    records = []
    restores = []
    started = time.monotonic()
    summary = {"head": git("rev-parse", "HEAD").decode().strip(), "profile": PROFILE,
               "initial_fingerprint": fingerprint(), "receipts": str(receipts)}
    print("RECEIPTS " + str(receipts), flush=True)
    try:
        selector = ROOT / "crates/codegen/xai-grok-shell/src/session/acp_session_impl/switch_projection.rs"
        if not re.search(r"const PRODUCTION_NATIVE_HISTORY_MODE:\s*NativeHistoryRequirement\s*=\s*"
                         r"NativeHistoryRequirement::Inactive\s*;", selector.read_text()):
            raise RuntimeError("coverage drift: production native history is no longer Inactive")
        summary["rustc"] = subprocess.check_output(["rustc", "--version"], cwd=ROOT,
                                                   env={**os.environ, **PROFILE}).decode().strip()
        if args.prove:
            prove(receipts, records, restores)
        checks(receipts, records, unlock=args.update_lock)
        summary["outcome"] = "GUARDS_PASS_WITH_FINDINGS"
        print("GUARDS_PASS_WITH_FINDINGS; full P1/P2/P3 are not green", flush=True)
        return 0
    except (Exception, KeyboardInterrupt) as error:
        summary["outcome"] = "FAILED"
        summary["error"] = str(error)
        print("FAILED " + str(error) + "; message /root with receipts=" + str(receipts), flush=True)
        return 1
    finally:
        summary.update({"runs": records, "restorations": restores,
                        "final_fingerprint": fingerprint(), "seconds": round(time.monotonic() - started, 3)})
        (receipts / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        print("SUMMARY " + str(receipts / "summary.json"), flush=True)


if __name__ == "__main__":
    sys.exit(main())
