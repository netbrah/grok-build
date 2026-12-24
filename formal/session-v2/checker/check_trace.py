"""Check observable session-v2 events, or compare fixtures to verdicts.tsv."""

import argparse
import json
from pathlib import Path
import re
import sys

from matrix import ROOT, read_matrix


class Violation(Exception):
    """Only a well-formed observation can witness a named violation."""


def fields(event, *keys):
    if not isinstance(event, dict) or set(event) != set(keys):
        raise ValueError(f"expected fields {keys}")
    return tuple(event[key] for key in keys)


def numbers(*values):
    if any(type(value) is not int or value < 0 for value in values):
        raise ValueError("expected nonnegative integers")


def strings(*values):
    if any(not isinstance(value, str) or not value for value in values):
        raise ValueError("expected nonempty strings")


def journal(events):
    # Acknowledgements give an independent oracle for the reverse-chain reader.
    acknowledged = []
    tails = {}
    for event in events:
        if event["op"] == "lease":
            _, gen, crc, prev, end, seal = fields(
                event, "op", "gen", "crc", "prev_gen", "prev_end_seq", "prev_end_crc32c")
            numbers(gen, crc, prev, end, seal)
            if gen != len(tails) + 1:
                raise Violation("SingleWriter")
            boundary = acknowledged[-1] if acknowledged else [0, 0, 0]
            if [prev, end, seal] != boundary:
                raise Violation("DamagedSealRejected")
            tails[gen] = end + 1
            acknowledged.append([gen, end + 1, crc])
        elif event["op"] == "frame":
            _, gen, seq, crc = fields(event, "op", "gen", "seq", "crc")
            numbers(gen, seq, crc)
            if seq != tails[gen] + 1:
                raise ValueError("non-contiguous physical segment")
            tails[gen] = seq
            if gen == len(tails):
                acknowledged.append([gen, seq, crc])
        else:
            op, frames = fields(event, "op", "frames")
            if op != "read" or not acknowledged or not isinstance(frames, list):
                raise ValueError("expected a journal read after acquisition")
            for frame in frames:
                if not isinstance(frame, list) or len(frame) != 3:
                    raise ValueError("invalid observed frame")
                numbers(*frame)
            if frames != acknowledged:
                raise Violation("SealedGenerationBoundaryExcludesLateWrites")
    if event["op"] != "read":
        raise ValueError("missing final journal read")


def compaction(events):
    checkpoints = []
    for event in events:
        if event["op"] == "compact":
            _, base, summary, native, through = fields(
                event, "op", "base", "canonical_summary_blob", "native_compaction_blob",
                "provider_replay_through_entry_id")
            numbers(base)
            if summary is not None:
                strings(summary)
            if native is not None:
                strings(native)
                numbers(through)
            elif summary is None or through is not None:
                raise ValueError("invalid local checkpoint")
            checkpoints.append((base, summary, native, through))
        else:
            op, target, sent, resume = fields(event, "op", "target", "blob", "through")
            if op != "project" or not checkpoints or target not in {"Claude", "Gemini", "Codex"}:
                raise ValueError("expected projection after compaction")
            numbers(resume)
            if sent is not None:
                strings(sent)
            expected = (None, 0)
            for base, summary, native, through in reversed(checkpoints):
                if target == "Codex" and native is not None:
                    expected = (native, through)
                    break
                if summary is not None:
                    expected = (summary, base)
                    break
            if (sent, resume) != expected:
                raise Violation("CrossProviderCompactionReadableFallback")
    if event["op"] != "project":
        raise ValueError("missing final compaction projection")


def replay(events):
    committed = set()
    pending = None
    retried = False
    for event in events:
        if event["op"] == "reject" and pending is None:
            _, block, target = fields(event, "op", "block_hash", "target_affinity")
            strings(block, target)
            pending = (block, target)
        elif event["op"] == "retry" and pending is not None:
            _, http, overlays = fields(event, "op", "http", "overlays")
            if type(http) is not int or not 100 <= http <= 599:
                raise ValueError("invalid HTTP status")
            if not isinstance(overlays, list):
                raise ValueError("expected a list of overlays")
            for pair in overlays:
                if not isinstance(pair, list) or len(pair) != 2:
                    raise ValueError("invalid overlay")
                strings(*pair)
            if http == 200:
                committed.add(pending)
            if sorted(overlays) != sorted(map(list, committed)):
                raise Violation("NoOverlayOnFailedRetry")
            pending = None
            retried = True
        elif event["op"] == "project" and pending is None:
            _, target, original, sent = fields(event, "op", "target_affinity", "original", "sent")
            if not isinstance(original, list) or not isinstance(sent, list):
                raise ValueError("expected lists of block hashes")
            strings(target, *original, *sent)
            if sent != [h for h in original if (h, target) not in committed]:
                raise Violation("SurgicalSigSuppressKeepsOtherTurns")
        else:
            raise ValueError("invalid retry sequence")
    if pending is not None or not retried:
        raise ValueError("missing retry")


PROFILES = {"codex": ["apply_patch"], "grok-build": ["Create", "Edit"]}


def pairing(events):
    names = []
    mapping = {}
    for event in events:
        if event["op"] == "complete":
            _, profile, name, call, result = fields(event, "op", "profile", "name", "call", "result")
            strings(profile, name, call, result)
            stem = call.partition("|")[0]
            if not stem or name not in PROFILES[profile] or stem != result.partition("|")[0]:
                raise ValueError("invalid canonical pair")
            names.append((name, stem))
        else:
            op, profile, target, live, pairs = fields(event, "op", "profile", "target", "live", "pairs")
            if op != "switch" or not names:
                raise ValueError("expected switch after completion")
            if target not in {"Responses", "Messages", "Chat", "GenerateContent", "Interactions"}:
                raise ValueError("unknown wire")
            if not isinstance(live, list) or not isinstance(pairs, list):
                raise ValueError("expected lists of tools and pairs")
            strings(profile, *live)
            for pair in pairs:
                strings(*fields(pair, "name", "call", "result"))
            if sorted(live) != PROFILES[profile]:
                raise Violation("LiveToolProfileIndependentOfHistory")
            if [pair["name"] for pair in pairs] != [name for name, _ in names]:
                raise Violation("HistoricalForeignToolProfileReplaysCleanly")
            used = set()
            for (_, stem), pair in zip(names, pairs):
                call, result = pair["call"], pair["result"]
                if target == "Messages" and not re.fullmatch(r"[A-Za-z0-9_-]{1,64}", call):
                    raise Violation("ToolCallIdConformsToTargetRegex")
                if call != result or call in used or mapping.setdefault((target, stem), call) != call:
                    raise Violation("ToolCallResultBijection")
                used.add(call)
    if event["op"] != "switch":
        raise ValueError("missing final switch")


CHECKS = {"JournalAtomicity": journal, "CompactionV2": compaction,
          "BindingReplay": replay, "ToolSchemaPairing": pairing}


def check(path, model=None):
    name, events = fields(json.loads(path.read_text()), "model", "events")
    if name not in CHECKS or (model and name != model) or not isinstance(events, list) or not events:
        raise ValueError("unknown model, wrong model or empty trace")
    stream = iter(events)
    try:
        CHECKS[name](stream)
    except Violation as exc:
        if list(stream):
            raise ValueError("events after first violation") from exc
        return str(exc)
    return "-"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--matrix", action="store_true", help="verify every registered trace")
    parser.add_argument("traces", type=Path, nargs="*")
    args = parser.parse_args()
    if args.matrix == bool(args.traces):
        parser.error("supply either --matrix or trace files")
    try:
        if args.matrix:
            cases = [(ROOT / "checker" / "traces" / row.case, row.model, row.invariant)
                     for row in read_matrix() if row.case.endswith(".json")]
        else:
            cases = [(path, None, "-") for path in args.traces]
    except (ValueError, OSError) as exc:
        print(f"FAIL matrix {exc}", file=sys.stderr)
        return 1
    failed = 0
    for path, model, expected in cases:
        try:
            actual = check(path, model)
            if actual != expected:
                raise ValueError(f"expected {expected}, got {actual}")
        except (ValueError, KeyError, TypeError, OSError) as exc:
            print(f"FAIL {path.name} {exc}", file=sys.stderr)
            failed += 1
    if failed:
        return 1
    print(f"PASS {len(cases)} traces")
    return 0


if __name__ == "__main__":
    sys.exit(main())
