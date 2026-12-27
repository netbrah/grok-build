#!/usr/bin/env python3
"""agent-smoke proxy-hold tap (W2-SEAT-GHOST saturation arm).

A drop-in wrapper around the fork wiretap that REFUSAL-PROOF saturates the
subagent concurrency slot. The sat arm needs one child to hold the single
GROK_MAX_CONCURRENT_SUBAGENTS=1 slot while a followup_task resumes a
completed seat (defect B: queued-resume false-success admission,
native.rs:497-502 + relay awaits started with no bound, native.rs:311-330).
Every model-mediated way of keeping that child alive (a `sleep` tool call,
an output count-out) was REFUSED by the child model on this build — it
recognises a resource-holding directive as a harness-fill probe and declines
(observed 2026-10-13 sat arm: filler1 declined `sleep 900`).

The fix is to saturate WITHOUT the model ever getting a turn: this tap
recognises the filler's FIRST request by a unique marker baked into its task
text and holds the HTTP stream open (SSE keepalive comments, no completion
frame) for ASMOKE_HOLD_MAX_S seconds. The child's slot stays occupied for
the whole cell because its turn never returns; the model is never asked to
cooperate. On a NON-marker request the tap is a byte-for-byte wiretap passthrough.

The held request body is never captured upstream and never forwarded, so the
marker + task text never land in req-NNN.json; only metadata and query-free paths
are appended to ASMOKE_HOLD_LOG (no keys, no bodies). That log is the
saturation proof the classifier grades on: with no hold event overlapping
the followup, the cell is INCONCLUSIVE, never a false green.

ROOT-SESSION GUARD (sat3 post-mortem, 20261013T084404Z): the phase-B prompt
p2 QUOTES the filler's task text, so every parent request from phase B on
carries the marker in its body (p2 persists in history; the filler's task
text never returns to the parent). A bare marker match therefore starves the
PARENT's own turn instead of the filler — sat3 held the parent's phase-B
request at 08:44:18 and the cell never even spawned filler1. Wire requests
carry the ACTING agent's own session in x-grok-session-id (measured: req-008
child fd5b vs req-009 parent e8aa), so the hold requires marker AND sid !=
parent. The parent sid is NOT guessed at the tap (a session's first request
carries no sid header at all — measured req-004/req-007 — and parent/child
second requests could race to bind a heuristic); it is delivered by the
runner, which learns it from session/new, via ASMOKE_HOLD_PARENT_SID_FILE.
With no parent bound, marker-bearing requests pass through and are logged
(hold_skip_unbound / hold_skip_parent) — never silently held: saturation
that cannot be attributed to a non-root session is INCONCLUSIVE, not a
false green.

Mechanism: the fork's `serve()` binds the module-global `Handler` and `main()`
calls `serve()`; we load the fork module by path (read-only), set
`wt.Handler = HoldHandler`, then run `wt.main()` unchanged so arg parsing,
ambient-key env seams, capture masking and passthrough forwarding stay the
fork's. Hook surface used: Handler._forward (decision point), Handler._read_body
(consume-once so a passthrough POST body survives for the base forwarder).

Config via env (never argv — a marker in argv is ps-visible, and the ambient
key rule is the same):
  ASMOKE_HOLD_MARKER  unique byte string a filler's request must contain to be
                      held; empty/omitted => pure passthrough (no holds).
  ASMOKE_HOLD_MAX_S   hold duration ceiling, seconds (default 200).
  ASMOKE_HOLD_LOG     JSONL path for hold_begin/hold_end/hold_skip_* events
                      (default none).
  ASMOKE_HOLD_PARENT_SID_FILE  file the runner writes the root session id
                      into; a marker-bearing request from THIS sid (or any
                      request while unbound) is never held.

This process is owned and launched by the agent-smoke harness; Wiretap.stop()
(SIGTERM) tears it down, and each request runs on its own ThreadingHTTPServer
thread, so a held stream never blocks the parent's concurrent requests.
"""
import importlib.util
import json
import os
import sys
import time

FORK_WIRETAP_DEFAULT = os.environ.get(
    "AGENT_SMOKE_WIRETAP",
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "wiretap.py"))


def _load_wiretap(path):
    spec = importlib.util.spec_from_file_location("wt_fork", path)
    if spec is None or spec.loader is None:
        raise RuntimeError("cannot load fork wiretap from %r" % path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _now_iso():
    # ISO-8601 UTC second-resolution is enough for overlap grading.
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


class _HoldLog:
    def __init__(self, path):
        self.path = path
        self.fh = None
        if path:
            try:
                self.fh = open(path, "a")
            except OSError:
                self.fh = None

    def write(self, rec):
        if self.fh is None:
            return
        try:
            self.fh.write(json.dumps(rec, sort_keys=True) + "\n")
            self.fh.flush()
        except OSError:
            pass


_UNSET = object()   # per-request body-stash sentinel (never a valid body)


def _read_parent_sid(psid_file):
    """Runner-delivered root session id (written right after session/new);
    None until the file exists with a value. Re-read per candidate request:
    a cheap stat+read only on marker-bearing bodies."""
    if not psid_file:
        return None
    try:
        with open(psid_file) as fh:
            return (fh.read().strip() or None)
    except OSError:
        return None


def make_hold_handler(wt, marker, hold_max_s, hlog, psid_file=""):
    base = wt.Handler
    marker_b = marker.encode("utf-8") if marker else b""

    class HoldHandler(base):
        # The hold decision must read the POST body BEFORE the base forwarder
        # does, and http.server reuses one handler instance across a keepalive
        # connection, so the body is stashed once and CONSUMED once: the base
        # _forward re-reads it via _read_body (get-once), and a hold clears the
        # stash so it never leaks into the next request on the same connection.
        def _read_body(self):
            stashed = getattr(self, "_asmo_body", _UNSET)
            if stashed is not _UNSET:
                self._asmo_body = _UNSET   # consume once
                return stashed
            return base._read_body(self)

        def _forward(self, method):
            if (marker_b and method == "POST"
                    and ("responses" in self.path
                         or "completions" in self.path)):
                self._asmo_body = base._read_body(self)   # read + stash
                path = self.path.partition("?")[0]
                sid = self.headers.get("x-grok-session-id") or ""
                parent = _read_parent_sid(psid_file)
                if (marker_b in self._asmo_body and parent
                        and sid and sid != parent):
                    self._asmo_body = _UNSET   # do not leak the held body
                    return self._asmo_hold(sid, path)
                if marker_b in self._asmo_body:
                    # Marker seen but NOT holdable (parent's own quoted p2
                    # history, or a pre-binding race): pass through, log it.
                    hlog.write({"event": "hold_skip_parent"
                                if sid == parent else "hold_skip_unbound",
                                "sid": sid, "path": path,
                                "ts": _now_iso()})
                return base._forward(self, method)   # passthrough via stash
            return base._forward(self, method)

        def _asmo_hold(self, sid, path):
            begin = _now_iso()
            t0 = time.time()
            hlog.write({"event": "hold_begin", "begin_ts": begin,
                        "sid": sid, "path": path})
            try:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
            except (BrokenPipeError, ConnectionResetError):
                hlog.write({"event": "hold_end", "end_ts": _now_iso(),
                            "sid": sid, "held_s": round(time.time() - t0, 1),
                            "reason": "client_gone_at_headers"})
                return
            deadline = time.time() + hold_max_s
            reason = "max_s"
            try:
                while True:
                    rem = deadline - time.time()
                    if rem <= 0:
                        break
                    piece = b": asmo-hold keepalive\n\n"
                    self.wfile.write(b"%x\r\n" % len(piece) + piece + b"\r\n")
                    self.wfile.flush()
                    # Sleep at most until the deadline; a short cadence keeps
                    # grok's client read-timeout from tripping on a long hold.
                    time.sleep(min(10.0, rem))
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                reason = "client_gone"     # grok aborted; slot released
            hlog.write({"event": "hold_end", "end_ts": _now_iso(),
                        "sid": sid, "held_s": round(time.time() - t0, 1),
                        "reason": reason})

    return HoldHandler


def main(argv=None):
    wt = _load_wiretap(FORK_WIRETAP_DEFAULT)
    marker = os.environ.get("ASMOKE_HOLD_MARKER", "")
    try:
        hold_max_s = float(os.environ.get("ASMOKE_HOLD_MAX_S", "200"))
    except ValueError:
        hold_max_s = 200.0
    if hold_max_s <= 0:
        hold_max_s = 200.0
    hlog = _HoldLog(os.environ.get("ASMOKE_HOLD_LOG", ""))
    wt.Handler = make_hold_handler(wt, marker, hold_max_s, hlog,
                                   psid_file=os.environ.get(
                                       "ASMOKE_HOLD_PARENT_SID_FILE", ""))
    # Reuse the fork's arg parsing / ambient-key env seams / serve() which
    # now binds our patched Handler.
    return wt.main(argv)


if __name__ == "__main__":
    sys.exit(main())
