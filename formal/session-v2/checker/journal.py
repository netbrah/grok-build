from dataclasses import dataclass
from typing import Optional

from common import Violation, fields, numbers, strings


@dataclass(frozen=True)
class SegmentCutRef:
    prev_gen: int
    prev_writer_uuid: str
    accepted_through_seq: int
    accepted_through_in_band_seq: int
    accepted_tail_crc32c: int

    @classmethod
    def parse(cls, record):
        if record is None:
            return None
        gen, writer, seq, band, crc = fields(
            record, "prev_gen", "prev_writer_uuid", "accepted_through_seq",
            "accepted_through_in_band_seq", "accepted_tail_crc32c")
        numbers(gen, seq, band, crc)
        strings(writer)
        return cls(gen, writer, seq, band, crc)


NON_DRIVER = {"SignalDelivered", "StepCancelRequested"}


class Branch:
    def __init__(self):
        self.entries = {}
        self.head = 0
        self.results = set()

    def ancestry(self):
        path = []
        entry = self.head
        while entry:
            path.append(entry)
            entry = self.entries[entry][0]["parent_entry_id"]
        return path[::-1]

    def pending(self):
        return {(entry, ordinal) for entry in self.ancestry()
                for ordinal in self.entries[entry][0]["ordinals"]} - self.results

    def apply(self, body, gen):
        kind = body["kind"]
        if kind == "ToolResult":
            _, entry, ordinal, interrupted = fields(body, "kind", "entry", "ordinal", "interrupted")
            numbers(entry, ordinal)
            if type(interrupted) is not bool:
                raise ValueError("expected interruption flag")
            key = (entry, ordinal)
            if key not in self.pending() or interrupted != (gen != self.entries[entry][1]):
                raise Violation("UnansweredCallRecoveredOnce")
            self.results.add(key)
        elif kind == "TxBatch":
            _, entry, parent, model, effort, ordinals, loads, overlays = fields(
                body, "kind", "entry_id", "parent_entry_id", "model", "effort",
                "ordinals", "loads", "overlays")
            if not all(isinstance(items, list) for items in (ordinals, loads, overlays)):
                raise ValueError("expected entry payload lists")
            numbers(entry, parent, *ordinals)
            strings(model, effort, *loads, *overlays)
            if self.pending() or len(set(ordinals)) != len(ordinals):
                raise Violation("UnansweredCallRecoveredOnce")
            if not entry or entry in self.entries or parent != self.head:
                raise Violation("TreeBranchHeadValidAfterRewind")
            self.entries[entry] = (body, gen)
            self.head = entry
        elif kind == "BranchHeadMoved":
            _, entry = fields(body, "kind", "leaf_entry_id")
            numbers(entry)
            if self.pending():
                raise Violation("UnansweredCallRecoveredOnce")
            if entry and entry not in self.entries:
                raise Violation("TreeBranchHeadValidAfterRewind")
            self.head = entry
        elif kind in NON_DRIVER | {"StepSettled", "StateDocUpdated", "StepProgressCheckpointed"}:
            fields(body, "kind")
        else:
            raise ValueError("unknown journal record")

    def check_view(self, event):
        _, bindings, loads, overlays, results = fields(
            event, "op", "bindings", "loads", "overlays", "results")
        for rows, width in ((bindings, 3), (loads, 2), (overlays, 2), (results, 2)):
            if not isinstance(rows, list):
                raise ValueError("expected branch records")
            for row in rows:
                if not isinstance(row, list) or len(row) != width:
                    raise ValueError("invalid branch record")
                numbers(row[0])
                if rows is results:
                    numbers(row[1])
                else:
                    strings(*row[1:])
        path = self.ancestry()
        active = [self.entries[i][0] for i in path]
        if (bindings != [[e["entry_id"], e["model"], e["effort"]] for e in active] or
                loads != [[e["entry_id"], v] for e in active for v in e["loads"]] or
                overlays != [[e["entry_id"], v] for e in active for v in e["overlays"]] or
                sorted(map(tuple, results)) != sorted(key for key in self.results if key[0] in path)):
            raise Violation("ActiveBranchOwnership")


@dataclass
class Reservation:
    writer: str
    phase: str = "reserved"
    tail: Optional[SegmentCutRef] = None


def verify_crc(stored, computed):
    numbers(stored, computed)
    if max(stored, computed) > 0xffffffff:
        raise ValueError("CRC32C outside the 32-bit range")
    if stored != computed:
        raise Violation("DamagedSealRejected")


class Journal:
    def __init__(self):
        self.leases = {}
        self.acknowledged = []
        self.branch = Branch()

    def reserve(self, event):
        _, gen, writer = fields(event, "op", "gen", "writer_uuid")
        numbers(gen)
        strings(writer)
        current = len(self.leases)
        if gen > current + 1:
            raise Violation("EmptyIntermediateLeaseGen")
        if gen <= current:
            raise Violation("SingleWriter")
        if current and self.leases[current].phase != "fenced":
            raise Violation("LeaseAdmission")
        self.leases[gen] = Reservation(writer)

    def crash(self, event):
        _, gen, fenced = fields(event, "op", "gen", "fenced")
        numbers(gen)
        if type(fenced) is not bool or not gen or gen != len(self.leases):
            raise ValueError("invalid crash observation")
        lease = self.leases[gen]
        if lease.phase not in {"reserved", "running"}:
            raise ValueError("writer already stopped")
        lease.phase = "fenced" if fenced else "crashed"

    def acknowledge(self, gen, seq, band, crc):
        lease = self.leases[gen]
        lease.tail = SegmentCutRef(gen, lease.writer, seq, band, crc)
        self.acknowledged.append([gen, seq, crc])

    def publish(self, event):
        _, gen, writer, crc, computed, record = fields(
            event, "op", "gen", "writer_uuid", "crc", "computed_crc", "cut")
        numbers(gen)
        strings(writer)
        cut = SegmentCutRef.parse(record)
        if gen not in self.leases or self.leases[gen].tail is not None:
            raise Violation("SingleWriter")
        lease = self.leases[gen]
        if gen != len(self.leases) or lease.phase != "reserved":
            raise Violation("EmptyIntermediateLeaseGen")
        verify_crc(crc, computed)
        prev = gen - 1
        while prev and self.leases[prev].phase == "fenced" and self.leases[prev].tail is None:
            prev -= 1
        if (cut.prev_gen if cut else 0) != prev:
            raise Violation("EmptyIntermediateLeaseGen")
        expected = self.leases[prev].tail if prev else None
        if cut != expected or writer != lease.writer:
            raise Violation("DamagedSealRejected")
        seq = cut.accepted_through_seq + 1 if cut else 1
        band = cut.accepted_through_in_band_seq + 1 if cut else 1
        lease.phase = "running"
        self.acknowledge(gen, seq, band, crc)

    def frame(self, event):
        _, gen, writer, seq, crc, computed, oob, body = fields(
            event, "op", "gen", "writer_uuid", "seq", "crc", "computed_crc",
            "out_of_band", "body")
        numbers(gen, seq)
        strings(writer)
        if gen not in self.leases or self.leases[gen].tail is None:
            raise Violation("SingleWriter")
        lease = self.leases[gen]
        tail = lease.tail
        if writer != lease.writer or seq <= tail.accepted_through_seq:
            raise Violation("DamagedSealRejected")
        if gen < self.acknowledged[-1][0]:
            return
        if lease.phase != "running":
            raise Violation("SingleWriter")
        verify_crc(crc, computed)
        if seq != tail.accepted_through_seq + 1:
            raise Violation("DamagedSealRejected")
        if type(oob) is not bool:
            raise ValueError("invalid frame class")
        if oob and body["kind"] not in NON_DRIVER:
            raise Violation("DriverTransitionsInBand")
        if body["kind"] == "LeaseReleased":
            fields(body, "kind")
            if self.branch.pending():
                raise Violation("UnansweredCallRecoveredOnce")
            lease.phase = "fenced"
        else:
            self.branch.apply(body, gen)
        band = tail.accepted_through_in_band_seq + int(not oob)
        self.acknowledge(gen, seq, band, crc)

    def read(self, event):
        _, frames = fields(event, "op", "frames")
        if not self.acknowledged or not isinstance(frames, list):
            raise ValueError("expected a journal read after publication")
        for frame in frames:
            if not isinstance(frame, list) or len(frame) != 3:
                raise ValueError("invalid observed frame")
            numbers(*frame)
        if frames != self.acknowledged:
            raise Violation("SealedGenerationBoundaryExcludesLateWrites")


def journal(events):
    log = Journal()
    handlers = {"reserve": log.reserve, "crash": log.crash, "lease": log.publish,
                "frame": log.frame, "view": log.branch.check_view, "read": log.read}
    for event in events:
        op = event["op"]
        if op not in handlers:
            raise ValueError("unknown journal event")
        handlers[op](event)
    if op != "read":
        raise ValueError("missing final journal read")
