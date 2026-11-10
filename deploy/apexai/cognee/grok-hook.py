#!/usr/bin/env python3
"""Run an APEX Cognee release hook script for an apexai (grok) hook event.

The release scripts expect the gemini/Claude snake_case payload. Grok sends
camelCase keys, so this adds the snake_case aliases and then execs the release
script with the adapted payload on stdin. ``--mark-compacted`` (PreCompact)
instead records the compaction time that gates the recall fork, and
``--injection-note`` (Stop) prints the text the recall fork injected this turn
as an expandable display-only systemMessage. Inert unless
the launcher hydrated Cognee for this process (APEXAI_COGNEE_ACTIVE=1).
Always fails open.
"""

import hashlib
import json
import os
import sys
import tempfile
from datetime import datetime, timezone

SCRIPTS = frozenset(
    {
        "session-start.py",
        "session-context-lookup.py",
        "store-user-prompt.py",
        "store-to-session.py",
        "pre-compact.py",
        "sync-session-to-graph.py",
    }
)

# snake_case key expected by the release -> grok key.
ALIASES = {
    "session_id": "sessionId",
    "turn_id": "promptId",
    "transcript_path": "transcriptPath",
    "tool_name": "toolName",
    "tool_input": "toolInput",
    "tool_output": "toolResult",
    "tool_response": "toolResult",
    "last_assistant_message": "lastAssistantMessage",
}

# Match the unchanged base script across script-only release repackaging.
FORKS = {"session-context-lookup.py": "e8fa06f28a0daade507b4b04cde8988c67e1478f3367ef314b2d23539b5a6b87"}

# Grok also fires Stop at session teardown; only real turn ends are captured.
TEARDOWN_STOP_REASONS = frozenset({"shutdown", "channel_closed"})


# Grok serializes shell output as a JSON array of byte values.
BYTE_TEXT_KEYS = frozenset({"output", "stdout", "stderr"})


def _is_byte_list(value) -> bool:
    return (
        isinstance(value, list)
        and bool(value)
        and all(type(item) is int and 0 <= item <= 255 for item in value)
    )


def decode_byte_text(value):
    if isinstance(value, dict):
        return {
            key: (
                bytes(item).decode("utf-8", "replace")
                if key in BYTE_TEXT_KEYS and _is_byte_list(item)
                else decode_byte_text(item)
            )
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [decode_byte_text(item) for item in value]
    return value


def normalize(payload: dict) -> dict:
    out = dict(payload)
    if "toolResult" in out:
        out["toolResult"] = decode_byte_text(out["toolResult"])
    for target, source in ALIASES.items():
        if target not in out and source in out:
            out[target] = out[source]
    return out


def mark_compacted(payload) -> int:
    """Record this session's compaction time for the recall fork."""
    state_dir = os.environ.get("COGNEE_PLUGIN_STATE_DIR", "")
    session = str(payload.get("sessionId") or payload.get("session_id") or "") if isinstance(payload, dict) else ""
    if not state_dir or not session or "/" in session or session.startswith("."):
        return 0
    marker_dir = os.path.join(state_dir, "compacted")
    os.makedirs(marker_dir, mode=0o700, exist_ok=True)
    marker = os.path.join(marker_dir, session)
    with tempfile.NamedTemporaryFile("w", dir=marker_dir, delete=False) as tmp:
        tmp.write(datetime.now(timezone.utc).isoformat(timespec="seconds"))
    os.replace(tmp.name, marker)
    return 0


# The host retains 10,000 characters of a display note.
NOTE_CHARS = 9800


def injection_note(payload) -> int:
    """Print this turn's injected memory: a one-line header, then the verbatim text."""
    if not isinstance(payload, dict) or payload.get("stopHookActive"):
        return 0
    if str(payload.get("reason") or "") in TEARDOWN_STOP_REASONS:
        return 0
    state_dir = os.environ.get("COGNEE_PLUGIN_STATE_DIR", "")
    session = str(payload.get("sessionId") or "")
    turn = str(payload.get("promptId") or "")
    if not state_dir or not session or not turn or "/" in session or session.startswith("."):
        return 0
    try:
        with open(os.path.join(state_dir, "injection", session + ".json"), encoding="utf-8") as fh:
            record = json.load(fh)
    except (OSError, ValueError):
        return 0
    if not isinstance(record, dict) or record.get("turn_id") != turn:
        return 0
    context = str(record.get("context") or "").strip()
    if not context:
        return 0
    pairs = sum(1 for line in context.splitlines() if line.startswith("Q: "))
    header = "memory injected into this prompt \u00b7 %d Q&A \u00b7 %.1f KB" % (
        pairs, len(context.encode("utf-8")) / 1024.0)
    if len(context) > NOTE_CHARS:
        context = context[:NOTE_CHARS] + "\n[clipped %d chars]" % (len(context) - NOTE_CHARS)
    sys.stdout.write(json.dumps({"systemMessage": header + "\n" + context}) + "\n")
    return 0


def main() -> int:
    if os.environ.get("APEXAI_COGNEE_ACTIVE") != "1":
        return 0
    args = sys.argv[1:]
    if args in (["--mark-compacted"], ["--injection-note"]):
        handler = mark_compacted if args[0] == "--mark-compacted" else injection_note
        try:
            return handler(json.loads(sys.stdin.buffer.read() or b"{}"))
        except ValueError:
            return 0
    release = os.environ.get("APEXAI_COGNEE_RELEASE_DIR", "")
    if not args or args[0] not in SCRIPTS or not release:
        return 0
    script = os.path.join(release, "scripts", args[0])
    if not os.path.isfile(script):
        return 0
    fork = os.path.join(os.path.dirname(os.path.abspath(__file__)), args[0])
    if args[0] in FORKS and os.path.isfile(fork):
        with open(script, "rb") as source:
            digest = hashlib.sha256(source.read()).hexdigest()
        if digest == FORKS[args[0]]:
            script = fork

    raw = sys.stdin.buffer.read()
    try:
        payload = json.loads(raw or b"{}")
    except ValueError:
        payload = None
    if isinstance(payload, dict):
        if "--stop" in args and str(payload.get("reason") or "") in TEARDOWN_STOP_REASONS:
            return 0
        raw = json.dumps(normalize(payload)).encode("utf-8")

    with tempfile.TemporaryFile() as spool:
        spool.write(raw)
        spool.flush()
        spool.seek(0)
        os.dup2(spool.fileno(), 0)
    os.execv(sys.executable, [sys.executable, script, *args[1:]])
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:  # fail open: a memory hook must never break a turn
        print(f"apexai cognee hook: {type(error).__name__}", file=sys.stderr)
        sys.exit(0)
