#!/usr/bin/env python3
"""Search session + trace + agent guidance + graph for context relevant to the user's prompt.

Runs on the Codex UserPromptSubmit hook. Calls ``cognee.recall`` once per
scope (``session``, ``trace``, ``session_context``, ``graph``) so every
layer the SessionManager holds (QA entries, agent trace steps, standing
agent guidance, and the graph knowledge built by ``improve()``) flows back
into Codex's context.

Configuration:
    Resolves session state via Cognee HTTP endpoints.

apexai fork of the release script (0.2.0-http.49ad48ee4867.4a42e0422d82,
sha256 e8fa06f2...b5a6b87). Differences:
  * Helpers import from the release scripts dir ($APEXAI_COGNEE_RELEASE_DIR).
  * Only the session (Q&A) scope is queried. Trace, agent-guidance, code and
    graph recall are off: they repeated in-context tool output or injected
    off-topic and LLM-written passages.
  * Nothing is injected until the session has compacted. grok-hook.py writes
    $COGNEE_PLUGIN_STATE_DIR/compacted/<session key> on PreCompact; only Q&A
    stored before that time is eligible, since later turns are still in
    context.
  * Q&A without the hook-written ``context`` field is dropped: those rows
    were created by server-side completions, not by real turns.
  * At most QA_TOP_K entries; question and answer capped at TRUNCATE_QUESTION
    and TRUNCATE_ANSWER characters.
  * A Q&A already injected since the latest compaction is skipped: that
    injection is still in context. injected_qa/<session key>.json holds the
    keys and resets when the compaction stamp changes.
  * Candidates are ranked by recall order blended with recency
    (QA_RECENCY_WEIGHT) and injected oldest first, so a later answer that
    replaced an earlier decision reads last.
  * The exact injected text is written to injection/<session key>.json with the
    turn id, so the Stop hook can show it as an expandable display-only note.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import sys
import tempfile
import time

# Helper modules live in the release scripts dir, not next to this fork.
sys.path.insert(
    0,
    os.path.join(os.environ["APEXAI_COGNEE_RELEASE_DIR"], "scripts")
    if os.environ.get("APEXAI_COGNEE_RELEASE_DIR")
    else os.path.dirname(__file__),
)
from _plugin_common import (
    authed_liveness,
    bounded_dim_mismatch_hint,
    clear_slow_streak,
    get_session_key,
    hook_log,
    load_resolved,
    mark_server_ready,
    notify,
    probe_health,
    quiet_hook_output,
    read_and_reset_save_counter,
    read_connection_state,
    recall_via_http,
    record_slow_probe,
    resolve_runtime_mode,
    resolve_session_key_from_payload,
    resolve_user,
    same_connection_target,
    server_ready_hint,
    service_url_is_local,
    set_session_key,
    slow_streak_threshold,
    write_connection_state,
)
from _recall_http import DOWN, SLOW, classify_transport_exception
from _capture_policy import redact
from cognee_statusline_render import render_status_for_host
from config import ensure_cognee_ready, get_dataset, get_session_id, load_config

#: Per-field caps for recall-audit.log lines (characters).
_AUDIT_PROMPT_CHARS = 2000
_AUDIT_CONTEXT_CHARS = 4000


def _audit_clip(value, limit: int) -> str:
    """Head of ``value`` for the audit log, marked when clipped."""
    text = str(value or "")
    if len(text) <= limit:
        return text
    return text[:limit] + f"…[+{len(text) - limit} chars]"


def _float_env(name: str, default: float) -> float:
    try:
        return float(os.environ.get(name, "") or default)
    except (TypeError, ValueError):
        return default


TOP_K = 5
TRUNCATE_ANSWER = 300
TRUNCATE_QUESTION = 300
TRUNCATE_RETURN = 400
TRUNCATE_GRAPH_CTX = 1500
RECENT_TRACE_FALLBACK_TOP_K = 5
GRAPH_TOP_K = 3
TRUNCATE_PASSAGE = 600
# Over-fetch so the compaction, provenance and already-injected filters still
# leave QA_TOP_K.
QA_FETCH_K = 20
QA_TOP_K = 3
QA_RECENCY_WEIGHT = 0.4
_QA_ID_LINE = re.compile(r"^Q&A ID: [^\n]*\n+", re.M)
_BLANK_RUN = re.compile(r"[ \t]*\n(?:[ \t]*\n)+")
_SPACE_RUN = re.compile(r"[ \t]{2,}")
# Smallest per-scope timeout worth dispatching; with less budget than this
# left, remaining scopes are skipped rather than fired with a doomed deadline.
MIN_SCOPE_TIMEOUT = 0.2


def _load_session_id() -> str:
    resolved = load_resolved(identity=False)
    session_id = resolved.get("session_id", "")
    if not session_id:
        config = load_config()
        session_id = get_session_id(config)
    return session_id


def _load_user_id() -> str:
    return load_resolved().get("user_id", "")


def _compacted_at(session_key: str) -> str:
    """UTC ISO time of this session's latest compaction, or "" if none."""
    state_dir = os.environ.get("COGNEE_PLUGIN_STATE_DIR", "")
    if not state_dir or not session_key or "/" in session_key or session_key.startswith("."):
        return ""
    try:
        with open(os.path.join(state_dir, "compacted", session_key), encoding="utf-8") as fh:
            stamp = fh.read().strip()
    except OSError:
        return ""
    return stamp if len(stamp) >= 19 else ""


def _record_injection(session_key: str, turn_id: str, output) -> None:
    """Overwrite this session's injection record; empty context when nothing was injected."""
    state_dir = os.environ.get("COGNEE_PLUGIN_STATE_DIR", "")
    if not state_dir or not session_key or "/" in session_key or session_key.startswith("."):
        return
    context = ""
    if isinstance(output, dict):
        context = str((output.get("hookSpecificOutput") or {}).get("additionalContext") or "")
    record_dir = os.path.join(state_dir, "injection")
    os.makedirs(record_dir, mode=0o700, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=record_dir)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        json.dump({"turn_id": turn_id, "context": context}, fh)
    os.replace(tmp, os.path.join(record_dir, session_key + ".json"))


def _qa_key(entry: dict) -> str:
    return str(entry.get("created_at") or "")


def _injected_qa_path(session_key: str) -> str:
    state_dir = os.environ.get("COGNEE_PLUGIN_STATE_DIR", "")
    if not state_dir or not session_key or "/" in session_key or session_key.startswith("."):
        return ""
    return os.path.join(state_dir, "injected_qa", session_key + ".json")


def _injected_since_compaction(session_key: str, compacted_at: str) -> set:
    """Keys of Q&A injected since ``compacted_at``; empty after a newer compaction."""
    path = _injected_qa_path(session_key)
    if not path:
        return set()
    try:
        with open(path, encoding="utf-8") as fh:
            record = json.load(fh)
    except (OSError, ValueError):
        return set()
    if not isinstance(record, dict) or record.get("compacted_at") != compacted_at:
        return set()
    return {k for k in record.get("keys") or [] if isinstance(k, str)}


def _remember_injected(session_key: str, compacted_at: str, keys: list) -> None:
    path = _injected_qa_path(session_key)
    if not path or not keys:
        return
    merged = sorted(_injected_since_compaction(session_key, compacted_at) | set(keys))
    os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path))
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        json.dump({"compacted_at": compacted_at, "keys": merged}, fh)
    os.replace(tmp, path)


def _select_qa(entries: list) -> list:
    """Top QA_TOP_K by recall rank blended with recency, returned oldest first."""
    n = len(entries)
    if n <= 1:
        return list(entries)
    by_age = sorted(range(n), key=lambda i: _qa_key(entries[i]))
    recency = {i: pos / (n - 1) for pos, i in enumerate(by_age)}
    scored = sorted(
        range(n),
        key=lambda i: (1 - QA_RECENCY_WEIGHT) * (1 - i / (n - 1)) + QA_RECENCY_WEIGHT * recency[i],
        reverse=True,
    )
    chosen = scored[:QA_TOP_K]
    return [entries[i] for i in sorted(chosen, key=lambda i: _qa_key(entries[i]))]


def _qa_before(entry: dict, cutoff: str) -> bool:
    """True for a hook-written Q&A row stored before ``cutoff`` (second precision)."""
    created = str(entry.get("created_at") or "")
    return bool(entry.get("context")) and len(created) >= 19 and created[:19] < cutoff[:19]


def _format_entry(entry: dict) -> str:
    """Format a single recall result according to its _source tag."""
    source = entry.get("source", "")

    if source == "graph_context":
        content = str(entry.get("content", "") or entry.get("text", ""))
        content = _QA_ID_LINE.sub("", content)
        content = _SPACE_RUN.sub(" ", _BLANK_RUN.sub("\n\n", content)).strip()
        if len(content) > TRUNCATE_PASSAGE:
            content = content[:TRUNCATE_PASSAGE] + "..."
        return f"[passage]\n{content}"

    if source == "session_context":
        content = str(entry.get("content", "") or entry.get("text", ""))[:TRUNCATE_GRAPH_CTX]
        return f"[agent-guidance]\n{content}"

    if source == "code":
        # Deterministic code-graph facts (ResponseCodeEntry): `text` is the
        # normalized renderable field; raw payloads keep full structure.
        content = str(entry.get("text", "") or entry.get("content", ""))[:TRUNCATE_GRAPH_CTX]
        return f"[code-graph]\n{content}"

    if source == "trace":
        origin = entry.get("origin_function", "?")
        status = entry.get("status", "")
        feedback = entry.get("session_feedback", "")
        mrv = entry.get("method_return_value", "")
        if isinstance(mrv, (dict, list)):
            mrv = json.dumps(mrv, default=str)
        mrv = str(mrv)[:TRUNCATE_RETURN]
        parts = [f"[trace] {origin} — {status}"]
        if feedback:
            parts.append(f"  feedback: {feedback}")
        if mrv:
            parts.append(f"  output: {mrv}")
        return "\n".join(parts)

    # session (QA) or generic
    q = entry.get("question", "")
    a = entry.get("answer", "")
    t = entry.get("time", "")
    lines = []
    if q:
        q = q[:TRUNCATE_QUESTION] + "..." if len(q) > TRUNCATE_QUESTION else q
        lines.append(f"[{t}] Q: {q}" if t else f"Q: {q}")
    if a:
        a_short = a[:TRUNCATE_ANSWER] + "..." if len(a) > TRUNCATE_ANSWER else a
        lines.append(f"A: {a_short}")
    return "\n".join(lines)


def _count_cross_session_hits(by_source: dict, session_id: str) -> int:
    """How many injected results came from outside this session.

    The session, trace and agent-guidance scopes are queried by ``session_id``,
    so everything they return is this session's own. Only the knowledge graph
    reaches across sessions: the bridge stamps every synced session document
    with a ``Session ID: <id>`` header (and distilled learnings keep the id in
    their heading), so a graph passage that does not mention the current id
    came from an earlier session — or from a ``remember``-ed document, which is
    knowledge this conversation never produced either. That is the number the
    memory header shows as ``N from past sessions``: what memory contributed
    that the model could not have known from this conversation alone.
    """
    count = 0
    for entry in by_source.get("graph_context") or []:
        if not isinstance(entry, dict):
            continue
        text = str(entry.get("content", "") or entry.get("text", "") or "")
        if not session_id or session_id not in text:
            count += 1
    return count


def _plural(n: int, word: str) -> str:
    return f"{n} {word}" if n == 1 else f"{n} {word}s"


def _memory_summary(
    total: int, cross_session: int, totals: dict, saves: dict, code_facts: int | None = None
) -> str:
    """The one-line ``Session memory: …`` header, in plain words.

    Codex has no glanceable status bar — this header, injected with the recalled
    context, is where the user sees what memory did — so it carries the same
    two numbers the Claude Code bar shows: this turn's hits (with the share
    that came from past sessions) and the session's running hit ratio, plus
    what the previous turn persisted::

        Session memory: 5 memory hits (3 from past sessions) · 12/40 turns had
        hits this session · saved last turn 1 prompt / 3 trace / 1 answer

    A session with no hit yet reads ``memory warming up (7 turns)`` instead of
    a bare ``0/7``. When the repo code lane is armed, ``N code facts`` follows
    the hit count (they are part of the total) so an indexed repo is visibly in
    play even at zero.
    """
    parts = [_plural(total, "memory hit")]
    if code_facts is not None:
        parts[0] += f", {_plural(int(code_facts or 0), 'code fact')}"
    cross = min(max(int(cross_session or 0), 0), total)
    if cross == 1:
        parts[0] += " (1 from a past session)"
    elif cross > 1:
        parts[0] += f" ({cross} from past sessions)"
    turns = int(totals.get("turns", 0) or 0)
    with_hits = int(totals.get("turns_with_hits", 0) or 0)
    if turns > 0:
        if with_hits > 0:
            parts.append(f"{with_hits}/{turns} turns had hits this session")
        else:
            parts.append(f"memory warming up ({_plural(turns, 'turn')})")
    parts.append(
        "saved last turn "
        f"{saves.get('prompt', 0)} prompt / {saves.get('trace', 0)} trace / "
        f"{saves.get('answer', 0)} answer"
    )
    return "Session memory: " + " · ".join(parts)


def _has_entry_content(entry: dict) -> bool:
    """Return True when a recall entry has useful content to inject."""
    source = entry.get("source", "")
    if source == "graph_context":
        return bool(str(entry.get("content", "") or entry.get("text", "")).strip())
    if source == "session_context":
        return bool(str(entry.get("content", "") or entry.get("text", "")).strip())
    if source == "code":
        return bool(str(entry.get("text", "") or entry.get("content", "")).strip())
    if source == "trace":
        fields = ("origin_function", "status", "session_feedback", "method_return_value")
    else:
        fields = ("question", "answer")
    return any(str(entry.get(field, "") or "").strip() for field in fields)


async def _recent_trace_fallback(session_id: str, user_id: str, top_k: int) -> list[dict]:
    """Return recent trace rows directly when semantic trace recall misses.

    Tool calls are chronological session context, not only semantic context. A
    casual next prompt often will not match the words in a tool output, but the
    agent still needs to see the recent tool calls it just made.
    """
    try:
        from cognee.infrastructure.session.get_session_manager import get_session_manager

        sm = get_session_manager()
        if not sm.is_available or not user_id:
            return []
        raw_trace = await sm.get_agent_trace_session(user_id=user_id, session_id=session_id)
        entries = list(raw_trace or [])[-top_k:]
    except Exception as exc:
        hook_log("trace_fallback_error", {"error": str(exc)[:200]})
        return []

    normalized: list[dict] = []
    for entry in entries:
        if hasattr(entry, "model_dump"):
            entry = entry.model_dump()
        elif hasattr(entry, "dict"):
            entry = entry.dict()
        elif hasattr(entry, "__dict__"):
            entry = dict(entry.__dict__)
        if not isinstance(entry, dict):
            continue
        entry["source"] = "trace"
        if _has_entry_content(entry):
            normalized.append(entry)
    return normalized


async def _run(prompt: str, cwd: str = "") -> dict | None:
    prompt = str(redact(prompt))
    config = load_config()
    runtime = resolve_runtime_mode()
    cloud_mode = runtime["mode"] == "http"
    # Readiness gate, redesigned (SDK-356): the recall attempt itself is the
    # probe. A fresh "ready" marker or a merely-stale/unknown state goes
    # STRAIGHT to recall — a successful scope call is an authenticated,
    # real-workload confirmation that beats any synthetic /health check, and
    # the recall budget already bounds the worst case. Probing survives only
    # as a cheap re-entry gate while the marker holds a KNOWN failure state,
    # so a confirmed-bad backend costs one bounded probe per prompt instead of
    # the full budget.
    service_url = runtime.get("base_url", "")
    probe_timeout = _float_env("COGNEE_READY_PROBE_TIMEOUT", 1.0)
    prior = read_connection_state()
    # Permissive on purpose: "same target" unless the two URLs provably differ,
    # so a recorded state still applies when a URL is unknown. Mirrors the
    # renderer's _url_mismatch (equivalence pinned by
    # tests/test_connection_target_match.py).
    prior_same_target = same_connection_target(service_url, str(prior.get("base_url") or ""))
    prior_state = str(prior.get("state") or ("ready" if prior.get("ready_at") else ""))
    known_bad = prior_same_target and prior_state in (
        "auth_failed",
        "unreachable",
        "server_error",
        "not_responding",
    )
    if known_bad:
        # Prefer an AUTHENTICATED probe so a bad/expired key is classified as
        # auth_failed instead of being masked as "ready" by an unauthenticated
        # /health 200. Fall back to /health only when the authed probe can't
        # classify (no key, or the endpoint is absent on an older server).
        state = authed_liveness(service_url, timeout=probe_timeout)
        if state == "unknown":
            health = probe_health(service_url, timeout=probe_timeout)
            state = {"ready": "ready", "down": "unreachable"}.get(health, health)
        if state == "ready":
            mark_server_ready(service_url)
            clear_slow_streak(service_url)
            # fall through to recall below
        else:
            if state in ("auth_failed", "unreachable", "server_error"):
                # A definitive verdict: refresh/replace the recorded failure.
                write_connection_state(state, service_url, detail="authed liveness probe")
                clear_slow_streak(service_url)
            # "slow"/"unknown" from the probe is NO verdict — keep the recorded
            # state untouched rather than promote a timeout to a failure.
            hook_log("recall_skipped_not_ready", {"base_url": service_url, "state": state})
            return None

    if not cloud_mode:
        await ensure_cognee_ready(config)

    session_id = _load_session_id()
    if not session_id:
        hook_log("no_session_id", {"event": "context_lookup"})
        return None

    # NOTE: the warmup-buffer drain deliberately does NOT run here. This hook
    # is synchronous on the keystroke->answer path, and replaying N buffered
    # entries (~1s of server work each) stalled the prompt for 10-30s after any
    # long turn (#298). The sibling hook on this same event
    # (store-user-prompt.py) drains instead; improve/SessionEnd re-drain too.
    saves_last_turn = read_and_reset_save_counter(session_id)

    # Run scopes independently: a failure in one (e.g. graph search hitting an
    # empty/locked Ladybug DB) must not discard hits already collected from the
    # others. cognee.recall loops over scopes and re-raises on the first failure,
    # so we call it once per scope and collect whatever succeeds.
    results: list = []
    # Cheap scopes first (tens of ms each), the graph search last: it is the
    # only call that can consume a full per-call timeout, and running it
    # earlier starved session_context out of the budget entirely. A single
    # graph scope on purpose: the server (cognee >= 1.4) aliases the old
    # graph_context scope to graph, so a graph_context + graph pair ran the
    # same full graph retrieval twice per prompt. HYBRID_COMPLETION combines
    # BM25 + vector + graph retrieval (with only_context=True the LLM
    # completion is skipped server-side either way).
    # Q&A only, and only once the session has compacted; see module docstring.
    compacted_at = _compacted_at(get_session_key())
    scope_specs = [(["session"], None, None)] if compacted_at else []
    if not compacted_at:
        hook_log("recall_skipped_not_compacted", {"session_key": get_session_key()})
    code_lane = {}
    if not cloud_mode:
        import cognee
        from cognee.modules.search.types import SearchType

        user = await resolve_user(_load_user_id())

    # Per-scope instrumentation (WS7 observability): capture {hits, elapsed_ms}
    # for every scope, keyed by its stable label. Pre-seed all scopes as
    # skipped, in canonical order and before the breaker-open branch below can
    # blank scope_specs, so the event always carries the full set; the loop
    # overwrites each scope that actually runs. Purely additive: it must not
    # touch recall results, ordering, or control flow, and must never raise into
    # the keystroke->answer path.
    per_scope: dict[str, dict] = {
        scope_list[0]: {"hits": 0, "elapsed_ms": 0, "skipped": True}
        for scope_list, _qtype, _profile in scope_specs
    }

    # Hard time-box: this hook is on the keystroke->answer path, so recall must
    # never be the long pole. Each scope gets a short per-call timeout, and the
    # whole loop stops once the overall budget is spent. Partial results are fine.
    recall_timeout = _float_env("COGNEE_RECALL_TIMEOUT", 5.0)
    budget_deadline = time.monotonic() + _float_env("COGNEE_RECALL_BUDGET", 6.0)
    # Respect the shared circuit breaker: when the server has been failing (tripped
    # by the explicit recall path), skip this per-prompt recall rather than hammering
    # a down backend on every keystroke. HTTP/cloud mode only.
    if cloud_mode:
        try:
            from _cognee_client import breaker_open

            _bopen, _bretry = breaker_open(service_url)
        except Exception:
            _bopen, _bretry = False, 0
        if _bopen:
            hook_log("recall_breaker_open", {"retry_in": _bretry})
            scope_specs = []
    # Health accounting for this prompt's recall attempts (the attempt IS the
    # probe): a scope that returns is proof of life; a refused connection is
    # proof of death; timeouts alone are no verdict and only feed the streak.
    scopes_ok = 0  # calls that returned (even empty — the server answered)
    scopes_answered_err = 0  # HTTP-level errors: reachable, but not healthy
    scope_timeouts = 0
    server_down = False
    auth_rejected = False  # 401/403: the server answered and rejected OUR key
    server_errors = 0  # 5xx answers: reachable but failing
    for scope_list, qtype, context_profile in scope_specs:
        # Clamp each call to what is left of the budget so a single scope can
        # never overshoot the deadline (previously a scope dispatched just
        # before the deadline could run a full recall_timeout past it). Below
        # the floor a call cannot return anything useful, so skip the
        # remaining scopes instead of firing a doomed request.
        remaining = budget_deadline - time.monotonic()
        if remaining < MIN_SCOPE_TIMEOUT:
            hook_log("recall_budget_exceeded", {"collected": len(results)})
            break
        scope_timeout = min(recall_timeout, remaining)
        # The code lane searches the indexed repo's own (narrow) dataset with
        # a structured query; every other scope keeps the session dataset.
        is_code_scope = bool(code_lane) and scope_list == ["code"]
        scope_dataset = code_lane["dataset"] if is_code_scope else get_dataset(config)
        scope_code_query = code_lane["code_query"] if is_code_scope else None
        part = None
        t0 = time.monotonic()
        try:
            if cloud_mode:
                part = recall_via_http(
                    prompt,
                    session_id=session_id,
                    top_k=QA_FETCH_K,
                    scope=scope_list,
                    only_context=True,
                    search_type=qtype,
                    context_profile=context_profile,
                    dataset=scope_dataset,
                    code_query=scope_code_query,
                    timeout=scope_timeout,
                )
            else:
                query_type = getattr(SearchType, qtype, None) if qtype else None
                part = await asyncio.wait_for(
                    cognee.recall(
                        prompt,
                        session_id=session_id,
                        top_k=TOP_K,
                        scope=scope_list,
                        only_context=True,
                        query_type=query_type,
                        user=user,
                        **({"context_profile": context_profile} if context_profile else {}),
                        **(
                            {"datasets": [scope_dataset], "code_query": scope_code_query}
                            if is_code_scope
                            else {}
                        ),
                    ),
                    timeout=scope_timeout,
                )
            if part:
                results.extend(part)
            scopes_ok += 1
        except Exception as exc:
            import urllib.error as _urlerr

            if isinstance(exc, asyncio.TimeoutError):
                verdict = SLOW  # pre-3.11 asyncio.TimeoutError isn't TimeoutError
            else:
                verdict = classify_transport_exception(exc)
            if isinstance(exc, _urlerr.HTTPError) and exc.code == 404 and scope_list == ["graph"]:
                # A dataset nobody has written to yet has no graph, and the
                # server answers the graph scope with 404 (DatasetNotFound)
                # until the first cognify lands. On a fresh install that is
                # every prompt of the first session — expected, not an error:
                # keep it out of recall_error and the health accounting
                # (scopes_answered_err) so real failures stay visible (SDK-469).
                hook_log("recall_graph_not_built", {"scope": scope_list, "dataset": scope_dataset})
            else:
                if isinstance(exc, _urlerr.HTTPError):
                    scopes_answered_err += 1
                    if exc.code in (401, 403):
                        auth_rejected = True
                    elif exc.code >= 500:
                        server_errors += 1
                elif verdict == SLOW:
                    scope_timeouts += 1
                elif verdict == DOWN:
                    server_down = True
                hook_log(
                    "recall_error",
                    {"scope": scope_list, "error": str(exc)[:200], "verdict": verdict},
                )
        finally:
            # hits = raw count from this scope's call (pre-bucketing/filtering);
            # elapsed_ms measured around the call, recorded even when it errored.
            per_scope[scope_list[0]] = {
                "hits": len(part or []),
                "elapsed_ms": round((time.monotonic() - t0) * 1000, 1),
            }
        if server_down:
            # Positively absent (refused/DNS): the remaining scopes would fail
            # the same way in milliseconds each — stop here.
            hook_log("recall_server_down", {"base_url": service_url})
            break
        if auth_rejected:
            # Every scope shares the same API key, so the remaining scopes are
            # doomed to the same 401/403 — don't spend the budget on them.
            hook_log("recall_auth_rejected", {"base_url": service_url})
            break

    # Fold this prompt's recall outcomes back into the shared health state.
    # Best-effort: accounting must never break the keystroke->answer path.
    try:
        if server_down:
            # Suppress the write during a genuine cold-start warm-up: a refused
            # connection with no prior ready marker for this URL is likely the
            # server still launching/migrating — stay quiet rather than flash a
            # false red (and don't feed the breaker with warm-up refusals).
            warming = not (prior_state == "ready" and prior_same_target)
            if not warming:
                write_connection_state(
                    "unreachable", service_url, detail="connection refused during recall"
                )
                clear_slow_streak(service_url)
                if cloud_mode:
                    try:
                        from _cognee_client import record_failure as _breaker_failure

                        _breaker_failure(
                            "connection refused",
                            service_url=service_url,
                            reason="unreachable",
                        )
                    except Exception:
                        pass
        elif auth_rejected and not scopes_ok:
            # The server answered and rejected the key — definitive, and the
            # same signal the pre-recall authed probe used to provide, now from
            # a real request. The re-entry gate's authed probe lifts the state
            # once the key is fixed.
            write_connection_state("auth_failed", service_url, detail="401/403 during recall")
            clear_slow_streak(service_url)
        elif scopes_ok:
            # The server answered — an authenticated, real-workload proof of
            # life. Refresh the marker only when it isn't already fresh-ready,
            # so steady-state prompts don't rewrite the file every keystroke.
            clear_slow_streak(service_url)
            if not server_ready_hint(service_url):
                mark_server_ready(service_url)
            if cloud_mode:
                try:
                    from _cognee_client import record_success as _breaker_success

                    _breaker_success(service_url)
                except Exception:
                    pass
        elif server_errors:
            # Reachable but failing (5xx on every answered scope, none ok):
            # record the state and, mirroring the explicit-search path, one
            # breaker failure for the prompt.
            write_connection_state("server_error", service_url, detail="5xx during recall")
            clear_slow_streak(service_url)
            if cloud_mode:
                try:
                    from _cognee_client import record_failure as _breaker_failure

                    _breaker_failure("http 5xx", service_url=service_url, reason="server_error")
                except Exception:
                    pass
        elif scope_timeouts and not scopes_answered_err:
            # Every attempted scope timed out and none got an HTTP answer: no
            # verdict on its own, but N consecutive such prompts are a pattern.
            # Escalate to "not_responding" — deliberately distinct from
            # "unreachable" (positively absent: refused/DNS): the server exists
            # but is not answering. A lone timeout never writes anything.
            streak = record_slow_probe(service_url)
            if streak >= slow_streak_threshold():
                write_connection_state(
                    "not_responding",
                    service_url,
                    detail="%d consecutive timeout-only prompts" % streak,
                )
                hook_log("slow_streak_escalated", {"base_url": service_url, "streak": streak})
    except Exception as exc:
        hook_log("recall_health_accounting_failed", {"error": str(exc)[:200]})

    # Bucket results by _source for human-readable output.
    # Local SDK mode returns Pydantic models (ResponseQAEntry, etc.); cloud
    # mode returns plain dicts via HTTP. Normalize to dicts here.
    by_source: dict[str, list] = {
        "session": [],
        "trace": [],
        "graph_context": [],
        "session_context": [],
        "code": [],
    }
    for r in results or []:
        if hasattr(r, "model_dump"):
            r = r.model_dump()
        if not isinstance(r, dict):
            continue
        # Python objects normalize to ``source`` while the HTTP compatibility
        # wire format deliberately follows upstream Cognee's ``_source`` tag.
        # Accept both at this boundary; treating an HTTP graph/trace item as a
        # session item drops it below because it has no question/answer fields.
        src = r.get("source") or r.get("_source") or "session"
        r["source"] = src
        # The graph scope tags results source=graph; keep the historical
        # graph_context bucket name so the status line, last_recall.json
        # consumers and the `g` counter stay stable.
        if src == "graph":
            r["source"] = "graph_context"
            src = "graph_context"
            if not r.get("content") and isinstance(r.get("payload"), dict):
                r["content"] = str(r["payload"].get("text") or "")
            if session_id and session_id in str(r.get("content") or ""):
                continue
        if src != "session" or not _qa_before(r, compacted_at):
            continue
        if not _has_entry_content(r):
            continue
        by_source.setdefault(src, []).append(r)
    already_injected = _injected_since_compaction(get_session_key(), compacted_at)
    fresh = [e for e in by_source["session"] if _qa_key(e) not in already_injected]
    if len(fresh) < len(by_source["session"]):
        hook_log("recall_skipped_already_injected",
                 {"skipped": len(by_source["session"]) - len(fresh)})
    by_source["session"] = _select_qa(fresh)

    if not cloud_mode and not by_source.get("trace"):
        fallback_traces = await _recent_trace_fallback(
            session_id,
            _load_user_id(),
            RECENT_TRACE_FALLBACK_TOP_K,
        )
        if fallback_traces:
            by_source["trace"].extend(fallback_traces)
            hook_log("trace_fallback_hit", {"count": len(fallback_traces)})

    counts = {k: len(v) for k, v in by_source.items()}
    total = sum(counts.values())
    cross_session_hits = _count_cross_session_hits(by_source, session_id)

    # Session-cumulative counter: how many prompts this session has seen and on
    # how many of them memory actually injected something — the "memory fired
    # on 12 of 40 turns" activation number in the header. Carried forward from
    # the marker only when the marker is ours (codex keeps a single shared
    # file, so another terminal may have prompted last); keyed by host session,
    # so a new session starts over and a resumed one continues.
    # apexai: one file per session (last_recall/<key>.json) so concurrent
    # sessions keep their own counts; the shared file seeds a session once.
    _session_key = get_session_key()
    _totals = {"turns": 0, "turns_with_hits": 0}
    _state = None
    try:
        from pathlib import Path as _Path

        _root = _Path(
            os.environ.get("COGNEE_PLUGIN_STATE_DIR")
            or (_Path.home() / ".apex" / "cognee" / "plugin-state")
        )
        _safe_key = bool(_session_key) and "/" not in _session_key and not _session_key.startswith(".")
        _state = (_root / "last_recall" / (_session_key + ".json")) if _safe_key else None
        _seed = _state if _state is not None and _state.exists() else _root / "last_recall.json"
        if _state is not None and _seed.exists():
            _prev = json.loads(_seed.read_text(encoding="utf-8"))
            _prev_totals = _prev.get("session_totals") if isinstance(_prev, dict) else None
            if (
                isinstance(_prev_totals, dict)
                and _session_key
                and str(_prev.get("session_key") or "") == _session_key
            ):
                _totals["turns"] = max(0, int(_prev_totals.get("turns", 0) or 0))
                _totals["turns_with_hits"] = max(
                    0, int(_prev_totals.get("turns_with_hits", 0) or 0)
                )
    except Exception:
        pass
    _totals["turns"] += 1
    if total > 0:
        _totals["turns_with_hits"] += 1

    # Write last-turn counts so the status line script can render them.
    # Best-effort; failure here must not break the hook output.
    try:
        if _state is None:
            raise ValueError("no usable session key")
        _state.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        _fd, _tmp = tempfile.mkstemp(dir=str(_state.parent))
        with os.fdopen(_fd, "w", encoding="utf-8") as _fh:
            _fh.write(json.dumps(
                {
                    "session_id": session_id,
                    "session_key": _session_key,
                    "ts": __import__("datetime")
                    .datetime.now(__import__("datetime").timezone.utc)
                    .isoformat(timespec="seconds"),
                    "hits": counts,
                    "cross_session_hits": cross_session_hits,
                    "per_scope": per_scope,
                    "saves_last_turn": saves_last_turn,
                    "session_totals": _totals,
                }
            ))
        os.replace(_tmp, str(_state))
    except Exception as exc:
        hook_log("last_recall_write_failed", {"error": str(exc)[:200]})

    # Build a visibility header so the user (via the assistant's
    # context) can tell that memory fired on this turn — both what it
    # recalled right now and what the previous turn persisted.
    status_line = render_status_for_host(_session_key)
    header = f"{status_line}\n" + _memory_summary(
        total,
        cross_session_hits,
        _totals,
        saves_last_turn,
        code_facts=counts.get("code", 0) if code_lane else None,
    )

    section_lines = []
    if by_source.get("session_context"):
        section_lines.append("=== Active agent guidance ===")
        for e in by_source["session_context"]:
            section_lines.append(_format_entry(e))
            section_lines.append("")
    if by_source.get("code"):
        section_lines.append("=== Code graph facts ===")
        for e in by_source["code"]:
            section_lines.append(_format_entry(e))
            section_lines.append("")
    if by_source.get("graph_context"):
        section_lines.append("=== Past-session passages ===")
        for e in by_source["graph_context"]:
            section_lines.append(_format_entry(e))
            section_lines.append("")
    if by_source.get("trace"):
        section_lines.append("=== Prior agent trace ===")
        for e in by_source["trace"]:
            section_lines.append(_format_entry(e))
            section_lines.append("")
    if by_source.get("session"):
        section_lines.append("=== Prior session turns ===")
        for e in by_source["session"]:
            section_lines.append(_format_entry(e))
            section_lines.append("")

    if total > 0:
        full_context = (
            f"{header}\n\nEarlier turns from this session, from before the last compaction "
            "(oldest first; a later answer supersedes an earlier one):\n\n"
            + "\n".join(section_lines).strip()
        )
        try:
            _remember_injected(get_session_key(), compacted_at,
                               [_qa_key(e) for e in by_source.get("session") or []])
        except Exception as exc:
            hook_log("injected_qa_write_failed", {"error": str(exc)[:200]})
        hook_log(
            "context_lookup_hit",
            {
                "counts": counts,
                "cross_session_hits": cross_session_hits,
                "session_totals": _totals,
                "per_scope": per_scope,
                "saves_last_turn": saves_last_turn,
            },
        )
        notify(f"injected context ({counts}); saves last turn {saves_last_turn}")
    else:
        # Zero results can mean a genuine miss OR that the embedding model changed
        # since indexing (stored vs query vectors differ in size, so nothing can
        # match). Only the local store is introspectable here; surface a one-line
        # actionable error when a mismatch is positively confirmed, else fall back
        # to the normal "no matches" line.
        dim_message = None
        if service_url_is_local(service_url):
            try:
                dim_message = await bounded_dim_mismatch_hint(timeout=2.0)
            except Exception as exc:
                hook_log("dim_check_error", {"error": str(exc)[:200]})
        if dim_message:
            full_context = f"{header}\n\n{dim_message}"
            hook_log("context_lookup_dim_mismatch", {"message": dim_message})
            notify(dim_message)
        else:
            full_context = f"{header}\n\n(no memory matches for this prompt)"
            hook_log(
                "context_lookup_empty",
                {"per_scope": per_scope, "saves_last_turn": saves_last_turn},
            )
            notify(f"no recall matches; saves last turn {saves_last_turn}")

    # Defense in depth for records ingested before ingress redaction existed.
    full_context = str(redact(full_context))

    # Audit log: persist bounded, redacted recall details per turn for debugging.
    try:
        from datetime import datetime as _dt
        from datetime import timezone as _tz
        from pathlib import Path as _Path

        from _logfiles import append_line as _append_log_line

        _audit = _Path(
            os.environ.get("COGNEE_PLUGIN_STATE_DIR")
            or (_Path.home() / ".apex" / "cognee" / "plugin-state")
        ) / "recall-audit.log"
        # Full prompt + full injected context per line averaged ~9 KB a turn and
        # made this the fastest-growing file in the state dir. The audit is for
        # seeing *what* was recalled, which the head of each field shows; the
        # complete context still reaches the model via additionalContext.
        _append_log_line(
            _audit,
            json.dumps(
                {
                    "ts": _dt.now(_tz.utc).isoformat(timespec="seconds"),
                    "session_id": session_id,
                    "prompt": _audit_clip(prompt, _AUDIT_PROMPT_CHARS),
                    "hits": counts,
                    "per_scope": per_scope,
                    "context": _audit_clip(full_context, _AUDIT_CONTEXT_CHARS),
                }
            ),
        )
    except Exception as exc:
        hook_log("recall_audit_write_failed", {"error": str(exc)[:200]})

    # A miss is operational state, not model context.  Keep its counters,
    # reason-coded event, audit record, and stderr notification above, but do
    # not manufacture a user-visible <hook_context> block.  This also prevents
    # a late/standalone no-op hook result from becoming a synthetic turn.
    if total == 0:
        return None

    # additionalContext is the MODEL injection channel and must carry the full
    # recalled content — trimming it to the status line would silently disable
    # memory for the model. systemMessage carries the short status for the
    # terminal (mirrors the claude-code integration); hosts that render
    # additionalContext directly will still show the full block.
    # apexai: one line, because the host folds multiline notes behind their first line.
    _summary = header.split("\n", 1)[-1]
    if _summary.startswith("Session memory: "):
        _summary = _summary[len("Session memory: "):]
    output = {
        "systemMessage": f"{status_line} \u00b7 {_summary}" if "\n" in header else header,
        "hookSpecificOutput": {
            "hookEventName": "BeforeAgent",
            "additionalContext": full_context,
        },
    }
    return output


def main():
    payload_raw = sys.stdin.read()
    if not payload_raw.strip():
        return

    try:
        payload = json.loads(payload_raw)
    except json.JSONDecodeError:
        return

    session_key_candidate, session_key_source = resolve_session_key_from_payload(payload)
    if session_key_candidate:
        set_session_key(session_key_candidate)
    hook_log(
        "context_lookup_session_key", {"source": session_key_source, "value": session_key_candidate}
    )
    if not get_session_key():
        hook_log("context_lookup_missing_session_key")
        return

    prompt = payload.get("prompt", "")
    if not prompt or len(prompt) < 5:
        return
    cwd = str(payload.get("cwd") or "") or os.getcwd()

    output = None
    try:
        with quiet_hook_output("session-context-lookup"):
            output = asyncio.run(_run(prompt, cwd))
    except Exception as exc:
        hook_log("context_lookup_exception", {"error": str(exc)[:200]})
    try:
        _record_injection(get_session_key(), str(payload.get("turn_id") or ""), output)
    except Exception as exc:
        hook_log("injection_record_failed", {"error": str(exc)[:200]})
    return output


if __name__ == "__main__":
    print(
        json.dumps(
            main()
            or {
                "hookSpecificOutput": {
                    "hookEventName": "BeforeAgent",
                    "additionalContext": "",
                }
            }
        )
    )
