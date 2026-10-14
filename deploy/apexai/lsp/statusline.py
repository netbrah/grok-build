#!/usr/bin/python3
"""APEXAI status line: language-server health, diagnostics, and session facts.

Row layout (up to 5 lines, the harness ceiling):
  1. one glyph per configured server, with its latest diagnostics summary, then
     the Cognee session-memory glyph when the launcher enabled it
  2-3. the latest errors, only while that report is fresh
  last. model, effort, context, cost, branch, session id

Pure local reads: /proc for server processes, the session's chat_history.jsonl
for <lsp-diagnostics> blocks. No network, no writes.

`statusline.py --details` prints every diagnostic from the latest report of the
newest session for the current directory (for use from the prompt's ! mode).

`statusline.py --turn-summary` is a Stop hook: it reads the hook event on stdin
and prints a {"systemMessage": ...} note for diagnostics reported this turn.
"""

import json
import os
import re
import sys
import time

RESET = "\033[0m"
DIM = "\033[2m"
GREEN = "\033[1;32m"
RED = "\033[1;31m"
AMBER = "\033[1;33m"
CYAN = "\033[36m"

DOT_UP = "\u25cf"
DOT_OFF = "\u25cb"
ERR = "\u2716"
WARN = "\u26a0"
MID = " \u00b7 "

TAIL_BYTES = 2 * 1024 * 1024
FRESH_CALLS = 3
STALE_CALLS = 10
DETAIL_LINES = 3
CLEAR_CALLS = 2
EDIT_WINDOW = 30
NOTE_CHARS = 250
HOST_NAMES = ("apexai", "grok")
BLOCK = re.compile(
    r"<system-reminder>\n<lsp-diagnostics>\n(.*?)\n</lsp-diagnostics>\n</system-reminder>", re.S
)
DIAG_LINE = re.compile(r"^  (error|warn)\[L(\d+)\]: (.*)$")
MORE_LINE = re.compile(r"^\u2026 and (\d+) more not shown$")
CALL_ID = re.compile(rb'"tool_call_id":"([^"]+)"')
ANSI = re.compile(r"\033\[[0-9;]*m")


def grok_home():
    return os.environ.get("GROK_HOME") or os.path.expanduser("~/.apexai")


def lsp_disabled():
    val = os.environ.get("GROK_LSP_TOOLS", "").strip().lower()
    if val in ("0", "false", "off", "no"):
        return True
    try:
        with open(os.path.join(grok_home(), "config.toml")) as f:
            for line in f:
                if re.match(r"^\s*lsp_tools\s*=\s*false\b", line):
                    return True
    except OSError:
        pass
    return False


def load_servers():
    try:
        with open(os.path.join(grok_home(), "lsp.json")) as f:
            data = json.load(f)
    except (OSError, ValueError):
        return []
    servers = []
    for name, cfg in data.items():
        if not isinstance(cfg, dict) or not cfg.get("command"):
            continue
        cmd = cfg["command"]
        base = os.path.basename(cmd)
        label = base[:-3] if base.endswith(".sh") else base
        exts = tuple(k.lower() for k in (cfg.get("extensionToLanguage") or {}))
        servers.append({"name": name, "cmd": cmd, "label": label, "exts": exts})
    return servers


# ---------------------------------------------------------------- processes


def proc_ppid(pid):
    try:
        with open("/proc/%d/stat" % pid) as f:
            stat = f.read()
        return int(stat[stat.rindex(")") + 2:].split()[1])
    except (OSError, ValueError, IndexError):
        return None


def proc_exe_name(pid):
    try:
        return os.path.basename(os.readlink("/proc/%d/exe" % pid))
    except OSError:
        return ""


def proc_argv0(pid):
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            return f.read().split(b"\0", 1)[0].decode("utf-8", "replace")
    except OSError:
        return ""


def proc_children(pid):
    kids = set()
    try:
        tasks = os.listdir("/proc/%d/task" % pid)
    except OSError:
        return kids
    for tid in tasks:
        try:
            with open("/proc/%d/task/%s/children" % (pid, tid)) as f:
                kids.update(int(x) for x in f.read().split())
        except (OSError, ValueError):
            continue
    return kids


def find_host():
    pid = os.getppid()
    for _ in range(8):
        if not pid or pid <= 1:
            return None
        if proc_exe_name(pid) in HOST_NAMES:
            return pid
        pid = proc_ppid(pid)
    return None


def host_descendants(host):
    argv = []
    for kid in proc_children(host):
        argv.append(proc_argv0(kid))
        for grandkid in proc_children(kid):
            argv.append(proc_argv0(grandkid))
    return [a for a in argv if a]


def server_state(server, descendants, disabled, host):
    """Return one of: off, setup, up, down, unknown."""
    if disabled:
        return "off"
    cmd = server["cmd"]
    if not (os.path.isfile(cmd) and os.access(cmd, os.X_OK)):
        return "setup"
    if host is None:
        return "unknown"
    paths = {cmd, os.path.realpath(cmd)}
    bases = {os.path.basename(cmd), server["label"]}
    for a in descendants:
        if a in paths or os.path.basename(a) in bases:
            return "up"
    return "down"


# -------------------------------------------------------------- diagnostics


def read_tail(path):
    with open(path, "rb") as f:
        f.seek(0, os.SEEK_END)
        size = f.tell()
        start = max(0, size - TAIL_BYTES)
        f.seek(start)
        data = f.read()
    lines = data.split(b"\n")
    if start > 0:
        lines = lines[1:]
    return lines


def parse_block(text):
    """Return {path: [(severity, line, message), ...]} for the last block, or None."""
    blocks = BLOCK.findall(text)
    if not blocks:
        return None
    files = {}
    current = None
    for line in blocks[-1].splitlines():
        m = DIAG_LINE.match(line)
        if m and current is not None:
            files[current].append((m.group(1), int(m.group(2)), m.group(3)))
            continue
        if MORE_LINE.match(line):
            continue
        if line.endswith(":") and not line.startswith(" "):
            current = line[:-1]
            files.setdefault(current, [])
    return files or None


def tool_result_text(raw):
    try:
        entry = json.loads(raw)
    except ValueError:
        return None
    if not isinstance(entry, dict):
        return None
    content = entry.get("content")
    if isinstance(content, list):
        content = "\n".join(c.get("text", "") for c in content if isinstance(c, dict))
    return content if isinstance(content, str) else None


def server_for(path, servers):
    ext = os.path.splitext(path)[1].lower()
    for s in servers:
        if ext in s["exts"]:
            return s["name"]
    return None


def collect_reports(history, servers, this_turn=False, edit_ids=None):
    """Latest report per server, plus the previous report of each file in it.

    A file edited after its report, with CLEAR_CALLS tool results since that edit
    and no newer report, is treated as clean: the harness reports nothing for a
    file whose problems are gone.

    Result: {server: {"calls": n, "files": {path: diags}, "prev": {path: set(msgs)}}}
    """
    edit_ids = edit_ids or {}
    last_edit = {}
    try:
        lines = read_tail(history)
    except OSError:
        return None
    reports = {}
    want_prev = {}
    calls = 0
    for raw in reversed(lines):
        # Injected reminders are also "user" entries; only a real prompt has prompt_index.
        if this_turn and raw.startswith(b'{"type":"user"') and b'"prompt_index"' in raw:
            break
        if b'"tool_result"' not in raw:
            continue
        m = CALL_ID.search(raw[:200])
        if m:
            edited_path = edit_ids.get(m.group(1).decode("ascii", "replace"))
            if edited_path:
                last_edit.setdefault(edited_path, calls)
        parsed = None
        if b"<lsp-diagnostics>" in raw:
            text = tool_result_text(raw)
            if text:
                parsed = parse_block(text)
        if parsed:
            by_server = {}
            for path, diags in parsed.items():
                owner = server_for(path, servers)
                if owner:
                    by_server.setdefault(owner, {})[path] = diags
            for owner, files in by_server.items():
                if owner not in reports:
                    files = {p: d for p, d in files.items()
                             if not (CLEAR_CALLS <= last_edit.get(p, -1) < calls)}
                    reports[owner] = {"calls": calls, "files": files, "prev": {}}
                    for path in files:
                        want_prev[path] = owner
                    continue
                for path, diags in files.items():
                    if want_prev.get(path) == owner:
                        reports[owner]["prev"][path] = {(d[0], d[2]) for d in diags}
                        del want_prev[path]
            if len(reports) == len(servers) and not want_prev:
                break
        calls += 1
    return reports


def recent_edits(transcript):
    """From the update stream's diffs: ({path: [(first, last), ...]}, {tool_call_id: path})."""
    ranges = {}
    ids = {}
    try:
        lines = read_tail(transcript)
    except OSError:
        return ranges, ids
    seen = 0
    for raw in reversed(lines):
        if b'"type":"diff"' not in raw or b'"completed"' not in raw:
            continue
        try:
            update = json.loads(raw)["params"]["update"]
        except (ValueError, KeyError, TypeError):
            continue
        for item in update.get("content") or []:
            if not isinstance(item, dict) or item.get("type") != "diff":
                continue
            meta = item.get("_meta") or {}
            spans = []
            for d in meta.get("details") or []:
                if isinstance(d, dict) and isinstance(d.get("new_line"), int):
                    spans.append((d["new_line"], d.get("new_string") or ""))
            if not spans and isinstance(meta.get("new_line"), int):
                spans.append((meta["new_line"], item.get("newText") or ""))
            path = item.get("path", "")
            for first, text in spans:
                ranges.setdefault(path, []).append((first, first + text.count("\n")))
            if update.get("toolCallId") and path:
                ids[update["toolCallId"]] = path
        seen += 1
        if seen >= EDIT_WINDOW:
            break
    return ranges, ids


def in_edit(path, line, ranges):
    # One line of slack: compilers often report a missing token on the next line.
    return any(a - 1 <= line <= b + 1 for a, b in ranges.get(path, ()))


def history_for(payload):
    transcript = payload.get("transcript_path") or ""
    if not transcript:
        return None
    return os.path.join(os.path.dirname(transcript), "chat_history.jsonl")


# ---------------------------------------------------------------- rendering


def visible_len(s):
    return len(ANSI.sub("", s))


def clip(s, width):
    if width <= 0 or visible_len(s) <= width:
        return s
    out = []
    shown = 0
    i = 0
    while i < len(s) and shown < width - 1:
        m = ANSI.match(s, i)
        if m:
            out.append(m.group(0))
            i = m.end()
            continue
        out.append(s[i])
        shown += 1
        i += 1
    return "".join(out) + "\u2026" + RESET


def age_text(calls):
    if calls == 0:
        return "now"
    return "%d call%s ago" % (calls, "" if calls == 1 else "s")


def summary_text(report):
    calls = report["calls"]
    files = report["files"]
    errors = sum(1 for d in files.values() for x in d if x[0] == "error")
    warns = sum(1 for d in files.values() for x in d if x[0] == "warn")
    if (not errors and not warns) or calls >= STALE_CALLS:
        return ""
    bits = []
    if errors:
        bits.append(RED + ERR + "%d" % errors + RESET)
    if warns:
        bits.append(AMBER + WARN + "%d" % warns + RESET)
    names = sorted(os.path.basename(p) for p, d in files.items() if d)
    where = names[0] + (" +%d" % (len(names) - 1) if len(names) > 1 else "")
    return (DIM + "(" + RESET + " ".join(bits) + " " + DIM + where + MID
            + age_text(calls) + ")" + RESET)


def server_line(servers, states, reports):
    parts = []
    for s in servers:
        state = states[s["name"]]
        if state == "up":
            glyph = GREEN + DOT_UP + RESET + " " + s["label"]
        elif state == "off":
            glyph = DIM + DOT_OFF + " " + s["label"] + RESET
        elif state == "unknown":
            glyph = DIM + "? " + s["label"] + RESET
        elif state == "setup":
            glyph = RED + DOT_UP + " " + s["label"] + RESET + DIM + " setup" + RESET
        else:
            glyph = RED + DOT_UP + " " + s["label"] + RESET + DIM + " down" + RESET
        report = (reports or {}).get(s["name"])
        if report and state != "off":
            summary = summary_text(report)
            if summary:
                glyph += " " + summary
        parts.append(glyph)
    return "  ".join(parts)


def rank_rows(report, ranges):
    """Diagnostics on lines the agent edited first, then ones new since the file's
    previous report, errors before warnings within each group."""
    rows = []
    for path, diags in report["files"].items():
        prev = report["prev"].get(path)
        for sev, line, msg in diags:
            edited = in_edit(path, line, ranges)
            new = prev is not None and (sev, msg) not in prev
            tag = "edited" if edited else ("new" if new else "")
            rank = (0 if edited else 1, 0 if new else 1, 0 if sev == "error" else 1, line)
            rows.append((rank, sev, path, line, msg, tag))
    rows.sort(key=lambda r: r[0])
    return rows


def detail_lines(reports, ranges, limit):
    queues = [[row for row in rank_rows(r, ranges) if row[5]] for r in sorted(
        (r for r in (reports or {}).values() if r["calls"] < FRESH_CALLS),
        key=lambda r: r["calls"])]
    rows = []
    while len(rows) < limit and any(queues):
        for q in queues:
            if q and len(rows) < limit:
                rows.append(q.pop(0))
    out = []
    for _, sev, path, line, msg, tag in rows:
        mark = (RED + ERR if sev == "error" else AMBER + WARN) + RESET
        label = CYAN + " " + tag + RESET if tag else ""
        out.append("  " + mark + " " + DIM + "%s:%d" % (os.path.basename(path), line) + RESET
                   + label + " " + msg)
    return out


def meta_line(payload):
    out = []
    model = (payload.get("model") or {}).get("display_name")
    effort = (payload.get("effort") or {}).get("level")
    if model:
        out.append(model + (" " + effort if effort else ""))
    ctx = payload.get("context_window") or {}
    pct = ctx.get("used_percentage")
    if isinstance(pct, (int, float)):
        limit = ctx.get("auto_compact_threshold_percent") or 80
        txt = "%d%% ctx" % pct
        out.append(AMBER + txt + RESET + DIM if pct >= limit else txt)
    cost = (payload.get("cost") or {}).get("total_cost_usd")
    if isinstance(cost, (int, float)) and cost >= 0.005:
        out.append("$%.2f" % cost)
    started = (payload.get("turn") or {}).get("started_at_ms")
    if isinstance(started, (int, float)):
        secs = max(0, int(time.time() - started / 1000.0))
        out.append("%dm%02ds" % divmod(secs, 60) if secs >= 60 else "%ds" % secs)
    branch = (payload.get("workspace") or {}).get("branch")
    if branch:
        out.append(branch)
    sid = payload.get("session_id")
    if sid:
        out.append(sid)
    if not out:
        return ""
    return DIM + MID.join(out) + RESET


COGNEE_FAIL_STATES = ("auth_failed", "unreachable", "server_error", "not_responding")
COGNEE_FAIL_FRESH = 30 * 60


def read_json(path):
    try:
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return {}
    return data if isinstance(data, dict) else {}


def count(mapping, key):
    try:
        return int((mapping or {}).get(key) or 0)
    except (TypeError, ValueError):
        return 0


def memory_health(state_dir, sid, base_url):
    """Connection verdict for this session from the hooks' local markers:
    (glyph colour, reason). Red only for a fresh recorded failure or an open
    recall breaker; green for a ready marker; otherwise unknown."""
    marker = read_json(os.path.join(state_dir, "conn-state", sid + ".json"))
    marked = str(marker.get("base_url") or "").rstrip("/")
    if marked and base_url and marked != base_url:
        marker = {}
    breaker = (read_json(os.path.join(state_dir, "recall-breaker.json")).get("servers") or {})
    entry = breaker.get(base_url) if isinstance(breaker, dict) else None
    if isinstance(entry, dict):
        try:
            if float(entry.get("cooldown_until") or 0) > time.time():
                return "down", str(entry.get("reason") or "unreachable")
        except (TypeError, ValueError):
            pass
    state = str(marker.get("state") or "")
    if state in COGNEE_FAIL_STATES:
        try:
            fresh = time.time() - float(marker.get("checked_at") or 0) <= COGNEE_FAIL_FRESH
        except (TypeError, ValueError):
            fresh = False
        return ("down", state) if fresh else ("unknown", "")
    if state == "ready":
        return "up", ""
    return "unknown", ""


def memory_part(payload):
    """Session-memory glyph with what recall injected this turn (s/t/g = session
    turns, traces, graph) and what the previous turn saved (p/t/a = prompt,
    traces, answer). Empty unless the launcher hydrated Cognee for this process."""
    if os.environ.get("APEXAI_COGNEE_ACTIVE") != "1":
        return ""
    state_dir = os.environ.get("COGNEE_PLUGIN_STATE_DIR") or ""
    sid = str(payload.get("session_id") or "")
    if not state_dir or not sid or "/" in sid:
        return ""
    base_url = (os.environ.get("COGNEE_BASE_URL") or "").rstrip("/")
    health, reason = memory_health(state_dir, sid, base_url)
    if health == "up":
        out = GREEN + DOT_UP + RESET + " memory"
    elif health == "down":
        out = RED + DOT_UP + " memory" + RESET + DIM + " " + reason + RESET
    else:
        out = DIM + DOT_OFF + " memory" + RESET
    recall = read_json(os.path.join(state_dir, "last_recall.json"))
    hits = recall.get("hits")
    if str(recall.get("session_key") or "") != sid or not isinstance(hits, dict):
        return out
    graph = count(hits, "graph_context") + count(hits, "session_context")
    out += DIM + " recall %ds/%dt/%dg" % (count(hits, "session"), count(hits, "trace"), graph)
    saves = recall.get("saves_last_turn")
    if isinstance(saves, dict):
        out += MID + "saved %dp/%dt/%da" % (
            count(saves, "prompt"), count(saves, "trace"), count(saves, "answer"))
    return out + RESET


def render(payload):
    width = 0
    try:
        width = int(os.environ.get("COLUMNS", "0"))
    except ValueError:
        pass
    lines = []
    servers = load_servers()
    memory = memory_part(payload)
    reports, ranges = None, {}
    if servers:
        disabled = lsp_disabled()
        host = None if disabled else find_host()
        descendants = host_descendants(host) if host else []
        states = {s["name"]: server_state(s, descendants, disabled, host) for s in servers}
        history = None if disabled else history_for(payload)
        ranges, ids = recent_edits(payload.get("transcript_path") or "") if history else ({}, {})
        reports = collect_reports(history, servers, edit_ids=ids) if history else None
        lines.append("  ".join(p for p in (server_line(servers, states, reports), memory) if p))
    elif memory:
        lines.append(memory)
    if reports and any(r["calls"] < FRESH_CALLS for r in reports.values()):
        lines.extend(detail_lines(reports, ranges, DETAIL_LINES))
    meta = meta_line(payload)
    if meta:
        lines.append(meta)
    return [clip(line, width) for line in lines]


# ------------------------------------------------------------------ details


def newest_history(cwd):
    root = os.path.join(grok_home(), "sessions", cwd.replace("/", "%2F"))
    best = None
    try:
        names = os.listdir(root)
    except OSError:
        return None
    for name in names:
        path = os.path.join(root, name, "chat_history.jsonl")
        try:
            mtime = os.stat(path).st_mtime
        except OSError:
            continue
        if best is None or mtime > best[0]:
            best = (mtime, path)
    return best[1] if best else None


def print_details():
    servers = load_servers()
    history = newest_history(os.getcwd())
    if not servers or not history:
        print("no language-server reports found for %s" % os.getcwd())
        return
    ranges, ids = recent_edits(os.path.join(os.path.dirname(history), "updates.jsonl"))
    reports = collect_reports(history, servers, edit_ids=ids) or {}
    if not reports:
        print("no diagnostics reported yet in %s" % os.path.dirname(history))
        return
    for s in servers:
        report = reports.get(s["name"])
        if not report:
            continue
        print("%s (%s)" % (s["label"], age_text(report["calls"])))
        current = None
        for _, sev, path, line, msg, tag in sorted(rank_rows(report, ranges), key=lambda r: (r[2], r[0])):
            if path != current:
                print("  " + path)
                current = path
            print("    %s L%d%s: %s" % (sev, line, " [" + tag + "]" if tag else "", msg))


def session_dir(session_id):
    if not session_id or "/" in session_id:
        return None
    root = os.path.join(grok_home(), "sessions")
    try:
        for ws in os.listdir(root):
            path = os.path.join(root, ws, session_id)
            if os.path.isfile(os.path.join(path, "chat_history.jsonl")):
                return path
    except OSError:
        pass
    return None


def turn_summary():
    """Stop hook: a plain-text note listing this turn's diagnostics on edited lines.

    Counts and server health live in the status row, so the note repeats neither.

    Prints {"systemMessage": ...} or nothing. Never blocks the stop.
    """
    try:
        event = json.loads(sys.stdin.read() or "{}")
    except ValueError:
        return
    if not isinstance(event, dict) or event.get("reason", "end_turn") != "end_turn":
        return
    if event.get("stopHookActive") or lsp_disabled():
        return
    servers = load_servers()
    sdir = session_dir(event.get("sessionId") or event.get("session_id") or "")
    if not servers or not sdir:
        return
    ranges, ids = recent_edits(os.path.join(sdir, "updates.jsonl"))
    reports = collect_reports(os.path.join(sdir, "chat_history.jsonl"), servers,
                              this_turn=True, edit_ids=ids) or {}
    queues = []
    for s in servers:
        report = reports.get(s["name"])
        if report:
            queues.append([r for r in rank_rows(report, ranges) if r[5] == "edited"])
    total = sum(len(q) for q in queues)
    if not total:
        return
    rows = []
    while any(queues):
        for q in queues:
            if q:
                rows.append(q.pop(0))
    message = ""
    shown = 0
    for _, sev, path, line, msg, _ in rows:
        entry = "%s %s:%d %s" % (ERR if sev == "error" else WARN, os.path.basename(path), line, msg)
        more = total - shown - 1
        tail = "\n+%d more" % more if more else ""
        candidate = (message + "\n" + entry) if message else entry
        if len(candidate + tail) > NOTE_CHARS:
            if not message:
                message = entry[:NOTE_CHARS - 12] + "\u2026"
                shown = 1
            break
        message = candidate
        shown += 1
    if shown < total:
        message += "\n+%d more" % (total - shown)
    sys.stdout.write(json.dumps({"systemMessage": message}) + "\n")


def main():
    if "--details" in sys.argv[1:]:
        print_details()
        return
    if "--turn-summary" in sys.argv[1:]:
        turn_summary()
        return
    try:
        payload = json.loads(sys.stdin.read() or "{}")
    except ValueError:
        payload = {}
    if not isinstance(payload, dict):
        payload = {}
    out = render(payload)
    sys.stdout.write("\n".join(out) + "\n")


if __name__ == "__main__":
    main()
