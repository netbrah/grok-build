from dataclasses import dataclass
from typing import Optional

from common import Violation, affinity, fields, numbers, strings


@dataclass(frozen=True)
class Checkpoint:
    canonical: int
    summary: Optional[str]
    native: Optional[str]
    provider: Optional[int]
    binding: tuple


def entry_ids(*ids):
    numbers(*ids)
    if 0 in ids:
        raise ValueError("entry ID zero is reserved for the root")


def checkpoint(event):
    _, canonical, summary, native, provider, source = fields(
        event, "op", "canonical_through_entry_id", "canonical_summary_blob",
        "native_compaction_blob", "provider_replay_through_entry_id", "source_binding")
    entry_ids(canonical)
    if summary is not None:
        strings(summary)
    if native is not None:
        strings(native)
        entry_ids(provider)
    elif summary is None or provider is not None:
        raise ValueError("inconsistent checkpoint blobs and cursors")
    return Checkpoint(canonical, summary, native, provider, affinity(source))


def projection(checkpoints, branch, calls, target):
    valid_cut_ids = set(branch) - calls
    for c in reversed(checkpoints):
        if c.native is not None and target == c.binding and c.provider in valid_cut_ids:
            return c.native, c.provider, branch[branch.index(c.provider) + 1:]
        if c.summary is not None and c.canonical in valid_cut_ids:
            return c.summary, c.canonical, branch[branch.index(c.canonical) + 1:]
    return None, 0, branch


def compaction(events):
    branch, checkpoints = [], []
    seen, calls = set(), set()
    head_version = rewrite = stop = 0
    pending = None
    observed = False

    for event in events:
        op = event["op"]
        if op in {"append", "pair"}:
            keys = ("entry_id",) if op == "append" else ("call_entry_id", "result_entry_id")
            _, *ids = fields(event, "op", *keys)
            entry_ids(*ids)
            if seen.intersection(ids) or len(set(ids)) != len(ids):
                raise ValueError("duplicate entry ID")
            seen.update(ids)
            if op == "pair":
                calls.add(ids[0])
            branch.extend(ids)
            head_version += 1
        elif op == "rewind":
            _, head = fields(event, "op", "entry_id")
            numbers(head)
            if head in calls or (head and head not in branch):
                raise ValueError("rewind must end at a closed ancestor")
            branch = branch[:branch.index(head) + 1] if head else []
            head_version += 1
        elif op == "begin" and pending is None and branch:
            _, canonical, source = fields(event, "op", "canonical_through_entry_id", "source_binding")
            entry_ids(canonical)
            pending = (head_version, rewrite, stop, canonical, affinity(source))
        elif op == "rewrite":
            fields(event, "op")
            rewrite += 1
        elif op == "stop" and pending is not None:
            fields(event, "op")
            stop += 1
        elif op == "compact" and pending is not None:
            record = event.copy()
            published = record.pop("published", None)
            if type(published) is not bool:
                raise ValueError("missing or invalid publication flag")
            c = checkpoint(record)
            head, watermark, generation, canonical, binding = pending
            pending = None
            observed = True
            if not published:
                continue
            if stop != generation:
                raise Violation("CancelledAttemptCannotPublish")
            if (head, watermark) != (head_version, rewrite):
                raise Violation("PublishedFromCurrentSnapshot")
            if (c.binding != binding or c.canonical != canonical or c.canonical not in branch
                    or (c.provider is not None and c.provider not in branch)):
                raise Violation("CheckpointProvenance")
            if c.canonical in calls:
                raise Violation("BaseSeqSplitsNoPair")
            if c.provider in calls:
                raise Violation("NativeCursorSplitsNoPair")
            checkpoints.append(c)
        elif op == "restore" and pending is None:
            checkpoints.append(checkpoint(event))
            observed = True
        elif op == "project" and pending is None and observed:
            _, target, blob, through, tail = fields(
                event, "op", "target_affinity", "blob", "through", "tail")
            numbers(through)
            if blob is not None:
                strings(blob)
            if not isinstance(tail, list):
                raise ValueError("expected ordered tail IDs")
            entry_ids(*tail)
            if (blob, through, tail) != projection(checkpoints, branch, calls, affinity(target)):
                raise Violation("CrossProviderCompactionReadableFallback")
        else:
            raise ValueError("invalid compaction sequence")
    if event["op"] != "project":
        raise ValueError("missing final compaction projection")
