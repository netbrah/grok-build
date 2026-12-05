#!/usr/bin/env python3
"""Project saved wire and session evidence into per-session checker traces."""
import argparse
import hashlib
import json
from pathlib import Path
import sys
import tomllib
from urllib.parse import urlsplit

sys.dont_write_bytecode = True
from common import digest, read_json
from evidence import CaptureParseError, output_items, read_captured_response, response_events, role, terminal, walk

UNKNOWN = "UNKNOWN"
BACKENDS = {"/messages": "msgs", "/responses": "resp", "/chat/completions": "cc"}
PROTECTED = {"thinking": ("thinking", "signature"), "redacted_thinking": ("data",),
             "reasoning": ("encrypted_content",)}
GROUPS = {"LivePending": "live", "AbandonedPending": "abandoned"}


def value_hash(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, ensure_ascii=False,
                                     separators=(",", ":")).encode()).hexdigest()


def bit(value):
    return "T" if value is True else "F" if value is False else UNKNOWN


def server_search(item):
    return item.get("type") == "server_tool_use" and isinstance(item.get("name"), str) and item["name"].startswith("tool_search_tool_")


def parts(body):
    if "messages" in body:
        return [item for message in body["messages"] if isinstance(message, dict)
                and isinstance(message.get("content"), list)
                for item in message["content"] if isinstance(item, dict)]
    return [item for item in body.get("input", []) if isinstance(item, dict)]


def streamed_response(path):
    header, events = read_captured_response(path)
    if "status" not in header:
        raise ValueError("paired response has no status header")
    return header, events


def sse_stream(text):
    return any(line.startswith(":") or line.partition(":")[0] in {"data", "event", "id", "retry"}
               for line in text.splitlines())


def transport_failure(path):
    lines = [line for line in path.read_text().splitlines() if line.strip()]
    header = json.loads(lines[0]) if lines else {}
    status = header.get("status")
    if not isinstance(status, int) or 200 <= status < 300:
        return None
    headers = header.get("headers", {})
    if any(key.lower() == "content-type" and "text/event-stream" in value.lower()
           for key, value in headers.items()):
        return None
    for line in lines[1:]:
        frame = json.loads(line).get("frame", "")
        if isinstance(frame, str) and sse_stream(frame):
            return None
    return status


def replay(body, backend, server_ids, client_ids):
    blocks = parts(body)
    raw = any(server_search(item) or item.get("type") == "tool_search_tool_result" for item in blocks)
    converted = {item.get("id") for item in blocks if item.get("type") == "tool_use"} & server_ids
    converted_results = {item.get("tool_use_id") for item in blocks if item.get("type") == "tool_result"} & server_ids
    paired = converted & converted_results
    clients = any(item.get("type") in {"tool_search_call", "tool_search_output"} for item in blocks)
    raw_calls = {item.get("id") for item in blocks if server_search(item)}
    raw_results = {item.get("tool_use_id") for item in blocks if item.get("type") == "tool_search_tool_result"}
    mode = "Selected" if raw_calls & raw_results & server_ids else "Inactive" if paired and not raw else UNKNOWN
    d2 = bit(bool(converted or converted_results or clients))
    if backend != "msgs" and server_ids:
        d2 = UNKNOWN
    if backend == "cc" and client_ids:
        d2 = UNKNOWN
    return {"mode": mode, "raw": bit(raw), "d2": d2}


def outer_index(run):
    records = []
    for path in sorted((run / "wire").glob("req-*.json")):
        if path.name.endswith(".receipt.json"):
            continue
        request = read_json(path)
        if request.get("method") == "POST" and isinstance(request.get("body"), dict):
            receipt_path = path.with_suffix(".receipt.json")
            response = path.with_suffix(".response")
            status = read_json(receipt_path).get("status") if receipt_path.is_file() else None
            if isinstance(status, int) and not 200 <= status < 300 and response.is_file() and not sse_stream(response.read_text()):
                continue
            records.append((path, request, value_hash(request["body"])))
    return records


def wire_witness(request, events, outer, run):
    candidates = [(path, record) for path, record, body_hash in outer
                  if record.get("path") == request["path"] and body_hash == value_hash(request["body"])]
    if len(candidates) != 1:
        return {"attribution": UNKNOWN, "reason": "outer request match is missing or ambiguous"}
    path, record = candidates[0]
    receipt = read_json(path.with_suffix(".receipt.json"))
    response = path.with_suffix(".response")
    return {"attribution": "matched", "request": str(path.relative_to(run)),
            "request_sha256": digest(path), "response_sha256": digest(response),
            "netapp": urlsplit(record.get("target_origin", "")).hostname == "llm-proxy-api.ai.eng.netapp.com",
            "status": receipt.get("status"), "complete": receipt.get("complete"),
            "redacted": bool(record.get("redacted") or receipt.get("redacted")),
            "expected": value_hash(response_events(response)), "actual": value_hash(events)}


def protected_witnesses(prior, body, request_path, model):
    comparisons = []
    current = parts(body)
    for source_path, source_model, item in prior:
        if source_model != model or item.get("type") not in PROTECTED:
            continue
        key = "id" if item.get("type") == "reasoning" else "thinking" if item.get("type") == "thinking" else "data"
        candidates = [part for part in current if part.get("type") == item["type"] and part.get(key) == item.get(key)]
        if len(candidates) != 1:
            continue
        for field in PROTECTED[item["type"]]:
            if not isinstance(item.get(field), str) or not item[field]:
                continue
            comparisons.append({"field": field, "source": source_path, "request": request_path,
                                "context": "same-model", "expected": value_hash(item[field]),
                                "actual": value_hash(candidates[0][field]) if field in candidates[0] else None})
    return comparisons


def native_snapshot(case, run):
    root = case / "session/native_history"
    native = {"present": root.is_dir(), "authority": (root / "authority.json").is_file(),
              "pending": (case / "session/pending_switch_projection").exists(),
              "target": UNKNOWN, "write_ack_order": UNKNOWN, "registration": UNKNOWN}
    copies = read_json(case / "native-copy-receipt.json") if (case / "native-copy-receipt.json").is_file() else []
    native["snapshot_expected"] = bool(copies)
    marker = case / "session/pending_switch_projection"
    if marker.is_file():
        native["marker_sha256"] = digest(marker)
    if not root.is_dir():
        return native, [], []
    documents = {str(path.relative_to(root)): read_json(path) for path in sorted(root.rglob("*.json"))}
    references = {}
    for value in documents.values():
        for item in walk(value):
            if set(item) == {"kind", "byte_len", "digest"}:
                key = (item["digest"], item["byte_len"])
                references[key] = item
    blobs = []
    for (sha, length), ref in sorted(references.items()):
        if not isinstance(sha, str) or len(sha) != 64 or any(c not in "0123456789abcdef" for c in sha):
            raise ValueError("invalid native blob reference")
        path = root / "blobs" / (sha + ".json")
        blobs.append({"kind": ref["kind"], "file": str(path.relative_to(run)), "expected": sha,
                      "byte_len": length, "present": path.is_file(),
                      "actual": digest(path) if path.is_file() else None,
                      "actual_bytes": path.stat().st_size if path.is_file() else None})
    if native["authority"] and "current.json" in documents:
        authority = documents["authority.json"]
        native["checkpoint_expected"] = authority["checkpoint"]["digest"]
        native["checkpoint_actual"] = digest(root / "current.json")
        native["high_water"] = authority.get("high_water", UNKNOWN)
    native["copy_fidelity"] = bool(copies) and all(
        not item.get("redacted") and item["source_sha256"] == item["sha256"] for item in copies)
    states = []
    native["checkpoints"] = []
    for label in ("backup.json", "current.json"):
        checkpoint = documents.get(label)
        if not checkpoint:
            continue
        ledger_ref = checkpoint.get("ledger", {}).get("digest")
        ledger = documents.get("blobs/" + str(ledger_ref) + ".json", {})
        lifecycle = ledger.get("lifecycle", {})
        native["checkpoints"].append({"file": label, "generation": checkpoint.get("generation", UNKNOWN),
                                      "commit_resolutions": [item.get("primary_resolution", UNKNOWN)
                                                             for item in ledger.get("transitions", [])]})
        for group, state in lifecycle.get("groups", {}).items():
            binding = group.split(":")[0]
            waiting = [value_hash(client["client_id"]) for client in lifecycle.get("waiting_clients", [])
                       if client.get("source", {}).get("producing_binding") == binding and client.get("delivery") == "Waiting"]
            term = lifecycle.get("terminal", {}).get(binding)
            states.append({"action": UNKNOWN, "checkpoint": label, "group": value_hash(group),
                           "observed_group": state, "grp": GROUPS.get(state, UNKNOWN),
                           "term": "none" if term is None else "cancelled" if term == "Cancelled" else UNKNOWN,
                           "waiting": waiting, "generation": checkpoint.get("generation", UNKNOWN)})
    checkpoint = documents.get("current.json", {})
    source = documents.get("blobs/" + str(checkpoint.get("source", {}).get("digest")) + ".json", {})
    native["responses"] = [{"status": item.get("status", UNKNOWN), "stream_complete": item.get("stream_complete", UNKNOWN),
                            "request": value_hash(item.get("request")), "occurrence": item.get("occurrence", UNKNOWN)}
                           for item in source.get("responses", [])]
    native["raw_blocks"] = [{"type": documents["blobs/" + item["block"]["digest"] + ".json"].get("type", UNKNOWN),
                             "fingerprint": value_hash(documents["blobs/" + item["block"]["digest"] + ".json"])}
                            for item in source.get("ordered_blocks", [])
                            if "blobs/" + item["block"]["digest"] + ".json" in documents]
    return native, blobs, states


def session_observation(case, run):
    path = case / "session/chat_history.jsonl"
    history = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
    event_path = case / "session/events.jsonl"
    events = [json.loads(line) for line in event_path.read_text().splitlines() if line.strip()] if event_path.is_file() else []
    completed = {event.get("tool_call_id") for event in events
                 if event.get("type") == "tool_completed" and event.get("outcome") == "success"}
    actions = [{"action": UNKNOWN, "observed": "tool_completed", "candidate_actions": ["Complete", "Late"],
                "client": value_hash(item["tool_call_id"]), "state": UNKNOWN,
                "evidence": str(path.relative_to(run)), "line": number}
               for number, item in enumerate(history, 1)
               if item.get("type") == "tool_result" and item.get("tool_call_id") in completed and not item.get("synthetic_reason")]
    return {"file": str(path.relative_to(run)), "sha256": digest(path), "items": len(history),
            "types": [item.get("type", UNKNOWN) for item in history],
            "discoveries": [{"type": item["item"].get("type", UNKNOWN), "fingerprint": value_hash(item["item"])}
                            for item in history if item.get("type") == "discovery"]}, actions


def adapt_case(case, run, outer):
    verdict_path = case / "verdict.json"
    status = read_json(verdict_path).get("status") if verdict_path.is_file() else None
    history_path = case / "session/chat_history.jsonl"
    if status == "SKIP" or not history_path.is_file():
        has_files = any(path.is_file() for path in (case / "session").rglob("*"))
        reason = "chat_history.jsonl is missing" if has_files else "no session evidence"
        if status == "SKIP":
            reason = "case SKIP, " + ("session evidence not checked" if history_path.is_file() else reason)
        return {"schema_version": 1, "id": case.name, "kind": "captured", "steps": [],
                "verdict": UNKNOWN, "reason": reason}
    history, actions = session_observation(case, run)
    native, blobs, states = native_snapshot(case, run)
    config_path = case / "effective-config.toml"
    config = tomllib.loads(config_path.read_text()).get("model", {}) if config_path.is_file() else {}
    observations = {"history": history, "native": native, "blobs": blobs, "states": states,
                    "actions": actions, "wire": [], "protected": [], "results": [], "side_sends": [], "discoveries": []}
    unknown = [{"field": field, "reason": "no ordered action or acknowledgment in the saved snapshots"}
               for field in ("Cancel", "Write", "CrashS", "Register", "MidSwitch", "marker-clear", "compaction")]
    steps, prior, server_ids, client_ids, issues = [], [], set(), set(), []
    retries = {"count": 0, "status_counts": {}, "request_indices": []}
    failed_requests = {}
    for path in sorted((case / "wire").glob("req-*.json")):
        request = read_json(path)
        if request.get("method") != "POST" or not isinstance(request.get("body"), dict):
            continue
        body = request["body"]
        classification = role(request)
        relative = str(path.relative_to(run))
        response = path.parent / path.name.replace("req-", "resp-").replace(".json", ".jsonl")
        status = transport_failure(response) if response.is_file() else None
        request_key = (request["path"], value_hash(body))
        if status is not None:
            retries["count"] += 1
            status_key = str(status)
            retries["status_counts"][status_key] = retries["status_counts"].get(status_key, 0) + 1
            retries["request_indices"].append(int(path.stem.removeprefix("req-")))
            if classification == "primary":
                failed_requests.setdefault(request_key, []).append(relative)
                continue
        if classification != "primary":
            observations["side_sends"].append({"request": relative, "role": classification,
                                               "action": "SideSend" if classification in {"title", "recap", "dashboard"} else UNKNOWN,
                                               "parent_state": UNKNOWN})
            continue
        header, events = streamed_response(response)
        failed_requests.pop(request_key, None)
        items = output_items(events)
        backend = next((value for suffix, value in BACKENDS.items() if request["path"].endswith(suffix)), UNKNOWN)
        model = body.get("model", UNKNOWN)
        if steps and steps[-1]["request_model"] != model:
            issues.append("Switch action/acknowledgment is UNKNOWN between differing request models")
        searched = any(server_search(item) or item.get("type") in {"tool_search_tool_result", "tool_search_call", "tool_search_output"} for item in items)
        declared = any(tool.get("type", "").startswith("tool_search") for tool in body.get("tools", []))
        completed = 200 <= header["status"] < 300 and terminal(events, request["path"])
        if not completed:
            issues.append("primary response is not a completed HTTP-2xx stream: " + relative)
        step = {"op": "turn", "b": backend, "sst": bit(config.get(model, {}).get("supports_search_tool")),
                "out": "ok" if completed else UNKNOWN, "searched": bit(searched) if completed else UNKNOWN,
                "searchable": "T" if declared else UNKNOWN, **replay(body, backend, server_ids, client_ids),
                "request": relative, "request_sha256": digest(path), "request_model": model,
                "response": str(response.relative_to(run)), "response_sha256": digest(response)}
        steps.append(step)
        observations["wire"].append(wire_witness(request, events, outer, run))
        observations["protected"].extend(protected_witnesses(prior, body, relative, model))
        result_ids = [item.get("tool_use_id") or item.get("call_id") for item in parts(body)
                      if item.get("type") in {"tool_result", "tool_search_tool_result", "tool_search_output", "function_call_output"}]
        observations["results"].append({"request": relative, "ids": [value_hash(value) for value in result_ids if value]})
        for item in items:
            if completed and server_search(item) and item.get("id") and any(
                    result.get("type") == "tool_search_tool_result" and result.get("tool_use_id") == item["id"] for result in items):
                server_ids.add(item["id"])
            if completed and item.get("type") == "tool_search_call" and item.get("call_id"):
                client_ids.add(item["call_id"])
            if completed and (server_search(item) or item.get("type") in {"tool_search_tool_result", "tool_search_call", "tool_search_output"}):
                fingerprint = value_hash(item)
                observations["discoveries"].append({"response": str(response.relative_to(run)), "type": item["type"],
                                                    "fingerprint": fingerprint,
                                                    "history_present": any(value["fingerprint"] == fingerprint for value in history["discoveries"]),
                                                    "native_present": any(value["fingerprint"] == fingerprint for value in native.get("raw_blocks", [])) if native["present"] else UNKNOWN})
            if item.get("type") in PROTECTED:
                prior.append((str(response.relative_to(run)), model, item))
    issues.extend("all transport attempts failed for primary request: " + ", ".join(requests)
                  for requests in failed_requests.values())
    if not steps and not failed_requests:
        issues.append("no primary requests were captured")
    for index, step in enumerate(steps):
        unknown.extend({"field": "steps[" + str(index) + "]." + key, "reason": "request/response does not reveal this state"}
                       for key in ("mode", "sst", "raw", "d2", "searchable", "searched", "out") if step[key] == UNKNOWN)
    return {"schema_version": 1, "id": case.name, "kind": "captured", "steps": steps,
            "observations": observations, "unknown": unknown, "incomplete": issues, "transport_retries": retries}


def adapt_run(run):
    run = Path(run).expanduser().resolve()
    summary = read_json(run / "summary.json")
    roster = read_json(run / "roster.json")["cases"]
    names = [item["id"].lower() for item in roster]
    if not names or len(names) != len(set(names)):
        raise ValueError("a nonempty distinct session roster is required")
    outer = outer_index(run)
    traces = []
    for name in names:
        try:
            traces.append(adapt_case(run / "redteam" / name, run, outer))
        except CaptureParseError as error:
            traces.append({"schema_version": 1, "id": name, "kind": "captured", "steps": [],
                           "verdict": UNKNOWN, "reason": str(error)})
    identity = {key: summary.get(key, UNKNOWN) for key in ("source_commit", "source_tree", "effective_config_sha256")}
    identity.update({key: summary.get("identity", {}).get(key, UNKNOWN) for key in ("binary_sha256", "version")})
    return {"schema_version": 1, "id": run.name, "kind": "captured-run", "evidence": str(run),
            "summary_sha256": digest(run / "summary.json"), "identity": identity, "roster": names, "traces": traces}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", type=Path)
    parser.add_argument("--case", help="emit one session's checker-compatible trace instead of the run bundle")
    args = parser.parse_args()
    try:
        bundle = adapt_run(args.run)
        value = next((trace for trace in bundle["traces"] if trace["id"] == args.case), None) if args.case else bundle
        if value is None:
            raise ValueError("requested case is not in the saved roster")
        print(json.dumps(value, indent=2))
        return 0
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
        print(json.dumps({"verdict": "INCONCLUSIVE", "error_category": type(error).__name__}))
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
