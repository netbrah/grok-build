#!/usr/bin/env python3
import argparse
import json
from pathlib import Path
import re

from capture import request_model
from common import read_json, write_json


def walk(value):
    if isinstance(value, dict):
        yield value
        for child in value.values():
            yield from walk(child)
    elif isinstance(value, list):
        for child in value:
            yield from walk(child)


def tool_names(body):
    names = []
    for tool in body.get("tools", []):
        if tool.get("name"):
            names.append(tool["name"])
        if tool.get("function", {}).get("name"):
            names.append(tool["function"]["name"])
        names.extend(function["name"] for function in tool.get("functionDeclarations", []) if "name" in function)
    return names


def role(request):
    body = request.get("body") or {}
    if request.get("method") != "POST":
        return "metadata"
    names = tool_names(body)
    if names == ["session_title"]:
        return "title"
    request_id = request.get("request_id", "")
    for prefix, label in (("xai-title-refresh-", "title"), ("xai-turn-summary-", "dashboard"),
                          ("xai-recap-", "recap"), ("xai-promptsuggest-", "prompt-suggestion")):
        if request_id.startswith(prefix):
            return label
    text = json.dumps(body, ensure_ascii=False)
    for fragment, label in (("Write an ultra-short dashboard line", "dashboard"),
                            ("Write ONE sentence recap body for a user returning from idle", "recap"),
                            ("Generate a session title for the conversation above.", "title")):
        if fragment in text:
            return label
    if any(item.get("type") == "compaction_trigger" for item in walk(body.get("input", []))):
        return "compaction"
    if names or body.get("tools"):
        return "primary"
    return "unknown"


class CaptureParseError(ValueError):
    pass


def sse_events(text, path):
    events, data = [], []
    lines = re.split(r"\r\n|\r|\n", text)
    if text.endswith(("\r", "\n")):
        lines.pop()
    for number, line in enumerate(lines, 1):
        if not line:
            payload = "\n".join(data)
            data.clear()
            if payload and payload != "[DONE]":
                try:
                    events.append(json.loads(payload))
                except json.JSONDecodeError as error:
                    raise CaptureParseError(
                        f"{path}: malformed captured SSE event ending at line {number}, JSON offset {error.pos}"
                    ) from None
        elif not line.startswith(":"):
            field, _, value = line.partition(":")
            if field == "data":
                data.append(value[1:] if value.startswith(" ") else value)
    if data:
        raise CaptureParseError(f"{path}: incomplete captured SSE event")
    return events


def read_captured_response(path):
    try:
        rows = [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]
    except json.JSONDecodeError as error:
        raise CaptureParseError(f"{path}: malformed capture record, JSON offset {error.pos}") from None
    frames = []
    for row in rows:
        frame = row.get("frame")
        if isinstance(frame, str):
            # Wiretap frame_index records omit the SSE event delimiter.
            frames.append(frame + "\n\n" if "frame_index" in row else frame)
    return rows[0] if rows else {}, sse_events("".join(frames), path)


def response_events(path):
    text = Path(path).read_text(errors="replace")
    if not text.strip():
        return []
    try:
        value = json.loads(text)
        return value if isinstance(value, list) else [value]
    except ValueError:
        return sse_events(text, path)


def output_items(events):
    items = []
    blocks = {}
    for event in events:
        kind = event.get("type")
        if kind == "response.output_item.done":
            items.append(event["item"])
        elif kind == "content_block_start":
            blocks[event["index"]] = dict(event["content_block"])
        elif kind == "content_block_delta":
            block = blocks.setdefault(event["index"], {})
            delta = event.get("delta", {})
            for key in ("text", "thinking", "signature"):
                if key in delta:
                    block[key] = block.get(key, "") + delta[key]
            if delta.get("type") == "input_json_delta":
                block["partial_json"] = block.get("partial_json", "") + delta["partial_json"]
        elif kind == "content_block_stop":
            block = blocks.pop(event["index"], {})
            if "partial_json" in block:
                block["input"] = json.loads(block.pop("partial_json"))
            items.append(block)
        if "candidates" in event:
            items.extend(part for candidate in event["candidates"] for part in candidate.get("content", {}).get("parts", []))
        if "content" in event and isinstance(event["content"], list) and kind not in ("content_block_start", "content_block_delta"):
            items.extend(event["content"])
        if "output" in event and kind not in ("response.completed", "response.output_item.done"):
            items.extend(event["output"])
    return items


def terminal(events, path):
    if path.endswith("/responses"):
        return any(event.get("type") == "response.completed" and event.get("response", {}).get("status") == "completed" for event in events)
    if path.endswith("/messages"):
        return any(event.get("type") == "message_stop" for event in events)
    if "/models/" in path:
        return any(candidate.get("finishReason") == "STOP" for event in events for candidate in event.get("candidates", []))
    return any(choice.get("finish_reason") in ("stop", "tool_calls") for event in events for choice in event.get("choices", []))


def load_rows(drive, actions):
    rows = []
    for path in sorted((Path(drive) / "wire").glob("req-*.json")):
        if path.name.endswith(".receipt.json"):
            continue
        request = read_json(path)
        receipt_path = path.with_suffix(".receipt.json")
        receipt = read_json(receipt_path) if receipt_path.exists() else {}
        response = path.with_suffix(".response")
        events = response_events(response) if response.exists() else []
        classification = role(request)
        for action in actions:
            if action.get("kind") == "compact" and action["start_sequence"] <= request["sequence"] <= action["end_sequence"] and classification == "primary":
                classification = "compaction"
        rows.append({"request": request, "receipt": receipt, "events": events,
                     "items": output_items(events), "role": classification,
                     "model": request_model(request["path"], request.get("body") or {}),
                     "request_path": str(path), "response_path": str(response)})
    return rows


def check_drive(drive, check="transport"):
    drive = Path(drive)
    actions = read_json(drive / "actions.json")
    rows = load_rows(drive, actions)
    primary = [row for row in rows if row["role"] == "primary"]
    relevant = [row for row in rows if row["role"] in ("primary", "compaction")]
    checks = {
        "primary_requests_present": bool(primary),
        "no_unknown_post_roles": not any(row["role"] == "unknown" for row in rows),
        "primary_http_200_complete": all(row["receipt"].get("status") == 200 and row["receipt"].get("complete") is True
                                         and not row["receipt"].get("error_category") for row in relevant),
        "primary_stream_terminals": all(terminal(row["events"], row["request"]["path"].split("?", 1)[0]) for row in relevant),
        "wire_fidelity_not_redacted": all(not row["request"].get("redacted") and not row["receipt"].get("redacted") for row in relevant),
        "responses_store_false": all(row["request"]["body"].get("store") is False for row in relevant if row["request"]["path"].endswith("/responses")),
        "actions_completed": bool(actions) and all(action.get("ok") is True for action in actions),
    }
    for action in actions:
        for expected in action.get("expected", []):
            text = action.get("text", "")
            candidate = re.sub(r"[,\s]", "", text) if expected.isdigit() else text
            checks[f"answer_{action['label']}_{expected}"] = bool(re.search(r"(?<!\d)" + re.escape(expected) + r"(?!\d)", candidate)) if expected.isdigit() else expected in candidate
    gemini = [row for row in primary if "/models/" in row["request"]["path"]]
    if check in ("gemini-declaration", "gemini-code"):
        checks["gemini_primary_present"] = bool(gemini)
        checks["codeExecution_declared"] = bool(gemini) and all(any("codeExecution" in tool for tool in row["request"]["body"].get("tools", [])) for row in gemini)
    if check == "gemini-code":
        turns = []
        for label in ("turn-1", "turn-2"):
            action = next((action for action in actions if action["label"] == label), None)
            turns.append([row for row in gemini if action and action["start_sequence"] <= row["request"]["sequence"] <= action["end_sequence"]])
        original = [item for row in turns[0] for item in row["items"] if "executableCode" in item or "codeExecutionResult" in item]
        replay = [item for item in walk(turns[1][0]["request"]["body"].get("contents", [])) if "executableCode" in item or "codeExecutionResult" in item] if turns[1] else []
        target = next((action.get("model") for action in actions if action["label"] == "turn-3"), None)
        switched = [row for row in primary if target and row["model"] == target]
        checks.update(
            two_gemini_turns=all(bool(turn) for turn in turns),
            same_gemini_model=all(bool(turn) for turn in turns) and turns[0][0]["model"] == turns[1][0]["model"],
            native_execution_observed=any("executableCode" in item for item in original) and any("codeExecutionResult" in item for item in original),
            native_executions_succeeded=any("codeExecutionResult" in item for item in original) and all(item["codeExecutionResult"].get("outcome") == "OUTCOME_OK" for item in original if "codeExecutionResult" in item),
            native_result_5736396=any(re.search(r"(?<!\d)5736396(?!\d)", re.sub(r"[,\s]", "", str(item.get("codeExecutionResult", {}).get("output", "")))) is not None for item in original),
            code_parts_ids_and_signatures_replayed=bool(original) and original == replay,
            target_switch_observed=bool(switched),
            no_foreign_gemini_parts=bool(switched) and all(not any(key in item for key in ("executableCode", "codeExecutionResult", "thoughtSignature")) for row in switched for item in walk(row["request"]["body"])),
        )
    calls_path = drive / "mcp-calls.jsonl"
    calls = [json.loads(line) for line in calls_path.read_text().splitlines()] if calls_path.exists() else []
    if check in ("messages-reuse", "messages-interleave"):
        messages = [row for row in primary if row["request"]["path"].endswith("/messages")]
        searches = [item for row in messages for item in row["items"] if item.get("type") == "server_tool_use" and item.get("name", "").startswith("tool_search_tool_")]
        results = [item for row in messages for item in row["items"] if item.get("type") == "tool_search_tool_result"]
        checks.update(
            bm25_native_declared=bool(messages) and any(tool.get("type", "").startswith("tool_search_tool_bm25_") for row in messages for tool in row["request"]["body"].get("tools", [])),
            bridge_withheld=bool(messages) and all(not {"search_tool", "use_tool"}.intersection(tool_names(row["request"]["body"])) for row in messages),
            native_search_pair=bool(searches) and any(result.get("tool_use_id") == search.get("id") for result in results for search in searches),
            deferred_mcp_schemas=any(tool.get("defer_loading") is True and tool.get("name", "").startswith("fleet__") for row in messages for tool in row["request"]["body"].get("tools", [])),
            fixture_execution=bool(calls) and all(not call["result"].get("isError") for call in calls),
        )
        if check == "messages-reuse":
            checks["finance_then_payroll_executed"] = [call["params"].get("name") for call in calls] == ["storage_volume_size", "storage_volume_size"] and [call["params"].get("arguments", {}).get("volume") for call in calls] == ["finance", "payroll"]
            second = next((action for action in actions if action["label"] == "turn-2"), None)
            checks["second_turn_does_not_search"] = second is not None and not any(item.get("type") == "server_tool_use" and item.get("name", "").startswith("tool_search_tool_") for row in messages if second["start_sequence"] <= row["request"]["sequence"] <= second["end_sequence"] for item in row["items"])
        else:
            interleaved = []
            for index, row in enumerate(messages):
                types = [item.get("type") for item in row["items"]]
                thoughts = [position for position, kind in enumerate(types) if kind == "thinking"]
                if len(thoughts) >= 2 and any(types[position] == "server_tool_use" for position in range(thoughts[0] + 1, thoughts[-1])):
                    interleaved.append(index)
            checks["thinking_search_interleave_observed"] = bool(interleaved)
            checks["first_next_request_200"] = bool(interleaved) and all(index + 1 < len(messages) and messages[index + 1]["receipt"].get("status") == 200 for index in interleaved)
    if check == "responses-client":
        responses = [row for row in primary if row["request"]["path"].endswith("/responses")]
        checks.update(
            client_mode_declared=any(tool.get("type") == "tool_search" and tool.get("execution") == "client" for row in responses for tool in row["request"]["body"].get("tools", [])),
            provider_search_call=any(item.get("type") == "tool_search_call" for row in responses for item in row["items"]),
            client_search_output_replayed=any(item.get("type") == "tool_search_output" for row in responses for item in row["request"]["body"].get("input", [])),
            refprobe_executed=any(call["params"].get("name") == "cluster_probe" and not call["result"].get("isError") for call in calls),
        )
    if check in ("compaction-local", "compaction-remote"):
        compacts = [row for row in rows if row["role"] == "compaction"]
        post = next((row for row in primary if compacts and row["request"]["sequence"] > compacts[-1]["request"]["sequence"]), None)
        pair = [*compacts, *([post] if post else [])]
        remote = check == "compaction-remote"
        checks.update(
            compact_and_next_primary_present=bool(compacts) and post is not None,
            native_search_preserved=bool(pair) and all(any(tool.get("type") == "tool_search" and tool.get("execution") == "client" for tool in row["request"]["body"].get("tools", [])) for row in pair),
            read_file_deferral_preserved=bool(pair) and all(any(tool.get("name") == "read_file" and tool.get("defer_loading") is True for tool in row["request"]["body"].get("tools", [])) for row in pair),
            output_cap_preserved=bool(pair) and all((row["request"]["body"].get("max_output_tokens", 0) >= 20000 if remote else row["request"]["body"].get("max_output_tokens") == 8192) for row in pair),
            trigger_matches_engine=bool(compacts) and all(any(item.get("type") == "compaction_trigger" for item in row["request"]["body"].get("input", [])) == remote for row in compacts),
            fresh_version_help_calls=[call["params"].get("arguments", {}).get("command") for call in calls if call["params"].get("name") == "cluster_probe"] == ["version", "help"],
        )
        if remote:
            checks["provider_compaction_output"] = any(item.get("type") == "compaction" for row in compacts for item in row["items"])
        else:
            run = drive.parents[1]
            artifacts = [read_json(path) for path in (run / "sessions").rglob("*.json") if "compaction_requests" in path.parts]
            checks["nonempty_successful_local_summary"] = any(item.get("summary") and not item.get("error") for artifact in artifacts for item in walk(artifact))
    if check == "model-switch":
        checks["two_primary_models"] = len({row["model"] for row in primary}) >= 2
        checks["switch_rpc_succeeded"] = any(action["kind"] == "switch" and "result" in action.get("rpc_response", {}) for action in actions)
    index = [{"request": row["request_path"], "response": row["response_path"], "role": row["role"],
              "model": row["model"], "sequence": row["request"]["sequence"],
              "status": row["receipt"].get("status"), "complete": row["receipt"].get("complete", False)} for row in rows]
    result = {"status": "PASS" if all(checks.values()) else "FAIL", "check": check, "checks": checks,
              "primary_requests": [item for item in index if item["role"] == "primary"],
              "compaction_requests": [item for item in index if item["role"] == "compaction"],
              "excluded_side_requests": [item for item in index if item["role"] not in ("primary", "compaction")],
              "all_request_count": len(rows)}
    write_json(drive / "evidence.json", result)
    return result


CHECKS = ("transport", "gemini-declaration", "gemini-code", "messages-reuse", "messages-interleave",
          "responses-client", "compaction-local", "compaction-remote", "model-switch")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Extract primary requests and check captured user behavior offline.")
    parser.add_argument("drive", type=Path)
    parser.add_argument("--check", choices=CHECKS, default="transport")
    arguments = parser.parse_args()
    result = check_drive(arguments.drive, arguments.check)
    print(json.dumps({"status": result["status"], "failed_checks": [key for key, ok in result["checks"].items() if not ok],
                      "primary_requests": len(result["primary_requests"]), "excluded_side_requests": len(result["excluded_side_requests"])}))
    raise SystemExit(0 if result["status"] == "PASS" else 1)
