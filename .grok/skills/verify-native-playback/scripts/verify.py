#!/usr/bin/env python3
import argparse
from contextlib import contextmanager, redirect_stdout
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import shutil
import subprocess
import sys
from types import SimpleNamespace
from urllib.parse import urlsplit

sys.dont_write_bytecode = True
SKILL = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SKILL / "helpers"))
from capture import Capture
from common import Redactor, digest, private_write, read_json, scrub_tree, sweep, toml_text, write_json
from evidence import CaptureParseError, output_items, read_captured_response, role, terminal, walk
from profiles import load_profile
from trace_adapter import adapt_run
from trace_invariants import check_invariants
import verify_grok as reused

REAL_HOME = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
EVIDENCE_ROOT = REAL_HOME / "k5s6-verification-evidence"
POST_LIMIT = 60
ROSTER = (
    "k5s6-smoke-sol", "k5s6-smoke-opus", "k5s6-smoke-qwen", "k5s6-smoke-grok",
    "k5s6-smoke-opus-searchon", "k5s6-native-opus-2turn-v2", "k5s6-native-sol-2turn",
    "ts-native-luna-2turn", "ts-native-terra61-2turn",
)
SELECTOR_CASE = "k5s6-native-opus-2turn-v2"
RESPONSES_CASES = {
    "k5s6-native-sol-2turn": "gpt-6.1-sol",
    "ts-native-luna-2turn": "gpt-6-luna",
    "ts-native-terra61-2turn": "gpt-6.1-terra",
}
VERIFIED, NOT_VERIFIED, INCONCLUSIVE = "VERIFIED", "NOT VERIFIED", "INCONCLUSIVE"


def result(verdict, reason, **details):
    return {"verdict": verdict, "reason": reason, **details}


def overall(checks):
    verdicts = [check["verdict"] for check in checks.values()]
    if NOT_VERIFIED in verdicts:
        return NOT_VERIFIED
    return VERIFIED if verdicts and all(value == VERIFIED for value in verdicts) else INCONCLUSIVE


def trace_verdict(trace, mode="constInactive", cut="demote", checker=None, timeout=15):
    checker = Path(checker) if checker else SKILL / "vendor/checker/check_trace.py"
    command = [sys.executable, "-B", str(checker), "-", mode, cut, "--python"]
    if not isinstance(trace, dict) or not isinstance(trace.get("steps"), list):
        return result(INCONCLUSIVE, "trace must be an object with a steps array")
    if trace.get("verdict") == "UNKNOWN":
        return result("UNKNOWN", trace["reason"])
    retries = trace.get("transport_retries", {"count": 0, "status_counts": {}, "request_indices": []})
    if not trace["steps"] and retries["count"] and trace.get("incomplete"):
        return result(INCONCLUSIVE, "; ".join(trace["incomplete"]), incomplete=trace["incomplete"], transport_retries=retries)
    try:
        invariants = check_invariants(trace)
    except (KeyError, TypeError, AttributeError) as error:
        return result(INCONCLUSIVE, "trace observations have an unsupported shape", error_category=type(error).__name__)
    try:
        checker_hash = digest(checker)
        process = subprocess.run(command, input=json.dumps(trace), capture_output=True, text=True, timeout=timeout)
    except (OSError, subprocess.TimeoutExpired) as error:
        return result(INCONCLUSIVE, "trace checker did not complete", error_category=type(error).__name__, argv=command)
    record = {"argv": command, "exit_code": process.returncode, "checker_sha256": checker_hash,
              "stdout_sha256": hashlib.sha256(process.stdout.encode()).hexdigest(),
              "stderr_sha256": hashlib.sha256(process.stderr.encode()).hexdigest()}
    try:
        receipt = json.loads(process.stdout)
    except ValueError:
        receipt = {}
    if not isinstance(receipt, dict):
        receipt = {}
    record["receipt"] = {key: receipt[key] for key in ("verdict", "complete", "id", "kind", "mode", "cut", "steps",
                                                      "matched_steps", "quotient_states", "engine", "history_model", "side_arm") if key in receipt}
    printed_fail = bool(re.search(r"(?m)^FAIL(?:\s|$)", process.stdout + "\n" + process.stderr))
    complete = (process.returncode == 0 and not process.stderr.strip() and receipt.get("complete") is True
                and receipt.get("id") == trace.get("id") and receipt.get("kind") == trace.get("kind", "")
                and receipt.get("mode") == mode and receipt.get("cut") == cut
                and type(receipt.get("steps")) is int and type(receipt.get("matched_steps")) is int
                and receipt["steps"] == len(trace["steps"]) and receipt["steps"] > 0
                and 0 <= receipt["matched_steps"] <= receipt["steps"]
                and receipt.get("engine") == "python-NativePlayback" and receipt.get("history_model") == "split"
                and receipt.get("side_arm") == "off" and receipt.get("verdict") in {"PASS", "FAIL"})
    details = {"checker": record, "invariants": invariants, "unknown": trace.get("unknown", []), "transport_retries": retries,
               "scope": "observed trace projection, not full lifecycle or TLC verification"}
    if printed_fail:
        return result(NOT_VERIFIED, "checker printed FAIL", **details)
    if not complete:
        return result(INCONCLUSIVE, "checker receipt is missing, incomplete, or does not match the requested trace/configuration", **details)
    if invariants["violations"]:
        return result(NOT_VERIFIED, "observed safety/byte invariant violation", **details)
    if trace.get("incomplete") or invariants["inconclusive"]:
        return result(INCONCLUSIVE, "captured evidence required by this trace is incomplete", incomplete=trace.get("incomplete", []), **details)
    if receipt["verdict"] == "FAIL":
        return result(NOT_VERIFIED, "no model execution accepts the observed trace", **details)
    if receipt.get("matched_steps") != receipt["steps"]:
        return result(INCONCLUSIVE, "checker PASS did not consume every trace step", **details)
    return result(VERIFIED, "model accepts the observed trace and its observed invariants hold", **details)


def trace_check(run, mode="constInactive", cut="demote"):
    try:
        bundle = adapt_run(run)
        checks = {trace["id"]: trace_verdict(trace, mode, cut) for trace in bundle["traces"]}
        verdict = overall(checks)
        if any(value == "UNKNOWN" for value in bundle["identity"].values()):
            verdict = INCONCLUSIVE if verdict != NOT_VERIFIED else verdict
        return result(verdict, "C4-trace checks saved evidence without builds or provider calls", evidence=bundle["evidence"],
                      summary_sha256=bundle["summary_sha256"], identity=bundle["identity"], model_mode=mode, model_cut=cut,
                      sessions=checks, roster=bundle["roster"], forwarded_POSTs=0,
                      transport_retries={trace["id"]: trace["transport_retries"] for trace in bundle["traces"]
                                         if "transport_retries" in trace},
                      observed_modes=sorted({step["mode"] for trace in bundle["traces"] for step in trace["steps"]}),
                      formal_provenance=read_json(SKILL / "provenance.json").get("formal", {}))
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
        return result(INCONCLUSIVE, "saved evidence could not be adapted or checked", error_category=type(error).__name__, forwarded_POSTs=0)


class PostBudgetExhausted(RuntimeError):
    pass


class ForwardedBudget:
    def __init__(self, path, run_id, unit_cap=POST_LIMIT):
        self.path, self.run_id, self.limit = Path(path), run_id, unit_cap
        self.path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.read()

    def update(self, reserve=False):
        fd = os.open(self.path, os.O_RDWR | os.O_CREAT, 0o600)
        with os.fdopen(fd, "r+") as stream:
            fcntl.flock(stream, fcntl.LOCK_EX)
            text = stream.read()
            state = json.loads(text) if text else {"schema_version": 1, "limit": POST_LIMIT, "used": 0, "runs": {}}
            rulings = state.get("rulings", [])
            authorized_cap = rulings[-1]["cumulative_cap"] if rulings else POST_LIMIT
            if state["limit"] not in (POST_LIMIT, 80) or not 0 <= state["used"] <= max(state["limit"], authorized_cap):
                raise ValueError("invalid shared POST budget")
            if self.limit != POST_LIMIT and self.limit != authorized_cap:
                raise ValueError("custom unit cap requires a matching recorded budget ruling")
            if reserve:
                if state["used"] >= self.limit:
                    raise PostBudgetExhausted("unit POST budget exhausted")
                state["used"] += 1
                state["runs"][self.run_id] = state["runs"].get(self.run_id, 0) + 1
            stream.seek(0)
            stream.write(json.dumps(state, indent=2) + "\n")
            stream.truncate()
            stream.flush()
            os.fsync(stream.fileno())
            return state

    def read(self):
        return self.update()

    def wrap(self, opener):
        budget = self

        class Opener:
            def open(self, request, **kwargs):
                if urlsplit(request.full_url).hostname != "llm-proxy-api.ai.eng.netapp.com":
                    raise ValueError("U1 forwards only to the NetApp proxy")
                if request.get_method() == "POST":
                    budget.update(reserve=True)
                return opener.open(request, **kwargs)

        return Opener()


@contextmanager
def command_receipts(records):
    original = subprocess.Popen
    processes = []

    def launch(argv, *args, **kwargs):
        record = {"argv": list(argv), "cwd": str(kwargs.get("cwd") or Path.cwd()),
                  "environment_names": sorted(kwargs.get("env", os.environ)), "exit_code": None}
        records.append(record)
        try:
            process = original(argv, *args, **kwargs)
        except OSError as error:
            record["error_category"] = type(error).__name__
            raise
        record["pid"] = process.pid
        processes.append((process, record))
        return process

    subprocess.Popen = launch
    try:
        yield
    finally:
        subprocess.Popen = original
        for process, record in processes:
            record["exit_code"] = process.poll()


def disk_check(run):
    location = Path("/System/Volumes/Data")
    if not location.is_dir():
        raise ValueError("this profile requires the Mac Data volume")
    free = shutil.disk_usage(location).free
    write_json(run / "disk.json", {"path": str(location), "free_bytes": free, "minimum_bytes": 7 * 1024**3})
    if free < 7 * 1024**3:
        raise ValueError("free disk is under 7 GiB; no live calls allowed")


def copy_native(source, destination):
    copied = []
    for name in ("native_history", "pending_switch_projection"):
        path = Path(source) / name
        paths = sorted(path.rglob("*")) if path.is_dir() else [path]
        for item in paths:
            if not item.exists() or item.is_dir():
                continue
            if item.is_symlink():
                raise ValueError("native snapshot contains a symlink")
            target = Path(destination) / item.relative_to(source)
            raw = item.read_bytes()
            clean = Redactor().scrub(raw)
            private_write(target, clean)
            copied.append({"file": str(target), "source_sha256": hashlib.sha256(raw).hexdigest(),
                           "sha256": digest(target), "redacted": raw != clean})
    return copied


def read_response(path):
    return read_captured_response(path)


def native_observation(case_dir, intended_row, second_prompt):
    case_dir = Path(case_dir)
    pair = None
    for request_path in sorted((case_dir / "wire").glob("req-*.json")):
        request = read_json(request_path)
        body = request.get("body") or {}
        if request.get("method") != "POST" or not request.get("path", "").endswith("/messages") or body.get("model") != intended_row or role(request) != "primary":
            continue
        response_path = request_path.parent / request_path.name.replace("req-", "resp-").replace(".json", ".jsonl")
        try:
            header, events = read_response(response_path) if response_path.exists() else ({}, [])
        except CaptureParseError as error:
            return {"selection": "Unknown", "reason": str(error), "row": intended_row}
        items = output_items(events)
        if pair is None:
            for item in items:
                if item.get("type") == "server_tool_use" and item.get("name", "").startswith("tool_search_tool_"):
                    native_result = next((value for value in items if value.get("type") == "tool_search_tool_result" and value.get("tool_use_id") == item.get("id")), None)
                    if native_result and header.get("status") == 200 and terminal(events, request["path"]):
                        pair = (item, native_result, request_path, response_path)
        messages = body.get("messages", [])
        if not pair or not any(second_prompt in value.get("text", "") for message in messages if message.get("role") == "user" for value in walk(message.get("content", []))):
            continue
        blocks = [block for message in messages for block in message.get("content", []) if isinstance(message.get("content"), list) and isinstance(block, dict)]
        call, native_result, first_request, first_response = pair
        native_root = case_dir / "session/native_history"
        files = sorted(native_root.rglob("*.json")) if native_root.is_dir() else []
        witness = {"row": intended_row, "response_request": str(first_request), "response": str(first_response),
                   "second_turn_request": str(request_path), "request_sha256": digest(request_path),
                   "native_history_files": len(files), "authority_present": (native_root / "authority.json").is_file()}
        raw_pair = call in blocks and native_result in blocks
        stored = [item for path in files for item in walk(read_json(path))]
        source_match = call in stored and native_result in stored
        copy_path = case_dir / "native-copy-receipt.json"
        copies = read_json(copy_path) if copy_path.is_file() else []
        witness["native_bytes_unredacted"] = bool(copies) and all(not item["redacted"] and item["source_sha256"] == item["sha256"] == digest(item["file"]) for item in copies)
        if raw_pair and witness["authority_present"] and source_match and witness["native_bytes_unredacted"] and header.get("status") == 200 and terminal(events, request["path"]):
            return {"selection": "Selected", "reason": "native search pair replays unconverted on the second turn and is present in the durable native store", **witness}
        d2_call = any(block.get("type") == "tool_use" and block.get("id") == call.get("id") for block in blocks)
        d2_result = any(block.get("type") == "tool_result" and block.get("tool_use_id") == call.get("id") for block in blocks)
        if d2_call and d2_result and not raw_pair:
            return {"selection": "Inactive", "reason": "second-turn request converts the provider's server_tool_use/tool_search_tool_result pair to ordinary tool_use/tool_result (D2)", **witness}
    return {"selection": "Unknown", "reason": "no complete native search response and attributable second-turn Messages replay were observed", "row": intended_row}


def responses_observation(case_dir, intended_row):
    case_dir = Path(case_dir)
    requests, pairs, earlier_calls = [], [], {}
    for request_path in sorted((case_dir / "wire").glob("req-*.json")):
        request = read_json(request_path)
        body = request.get("body") or {}
        if request.get("method") != "POST" or not request.get("path", "").endswith("/responses") or body.get("model") != intended_row or role(request) != "primary":
            continue
        tools = [tool for tool in body.get("tools", []) if isinstance(tool, dict)]
        fields = [{"index": index, "type": tool.get("type"), "name": tool.get("name")}
                  for index, tool in enumerate(tools) if tool.get("defer_loading") is True]
        inputs = body.get("input", [])
        calls = [(index, item) for index, item in enumerate(inputs) if isinstance(item, dict) and item.get("type") == "tool_search_call"]
        outputs = [(index, item) for index, item in enumerate(inputs) if isinstance(item, dict) and item.get("type") == "tool_search_output"]
        for call_index, call in calls:
            call_id = call.get("call_id")
            if not isinstance(call_id, str) or not call_id or call.get("execution") != "client" or call_id not in earlier_calls:
                continue
            matched = [(index, item) for index, item in outputs if item.get("execution") == "client" and item.get("call_id") == call_id]
            if len(matched) == 1 and call_index < matched[0][0]:
                pairs.append({"call_id": call_id, "request": str(request_path), "call_index": call_index,
                              "output_index": matched[0][0], **earlier_calls[call_id]})
        requests.append({"request": str(request_path), "sha256": digest(request_path), "deferred_tool_fields": fields,
                         "client_search_declared": any(tool.get("type") == "tool_search" and tool.get("execution") == "client" for tool in tools),
                         "input_search_calls": len(calls), "input_search_outputs": len(outputs)})
        response_path = request_path.parent / request_path.name.replace("req-", "resp-").replace(".json", ".jsonl")
        if response_path.is_file():
            header, events = read_response(response_path)
            if header.get("status") == 200 and terminal(events, request["path"]):
                for item in output_items(events):
                    call_id = item.get("call_id")
                    if item.get("type") == "tool_search_call" and item.get("execution") == "client" and isinstance(call_id, str) and call_id:
                        earlier_calls[call_id] = {"source_request": str(request_path), "source_response": str(response_path),
                                                  "source_response_sha256": digest(response_path)}
    return {"row": intended_row, "requests": requests,
            "defer_loading_true": any(item["deferred_tool_fields"] for item in requests),
            "client_search_declared": any(item["client_search_declared"] for item in requests),
            "client_search_pairs": pairs}


def regression_attempts(case_dir):
    directories = [(1, case_dir)] if case_dir.is_dir() else []
    for path in case_dir.glob("attempt-*"):
        match = re.fullmatch(r"attempt-([0-9]+)", path.name)
        if match and int(match[1]) >= 2 and path.is_dir():
            directories.append((int(match[1]), path))
    attempts = []
    for number, path in sorted(directories):
        verdict_file = path / "verdict.json"
        verdict = read_json(verdict_file) if verdict_file.is_file() else {}
        counts = {}
        for response in sorted((path / "wire").glob("resp-*.jsonl")):
            with response.open() as stream:
                header = json.loads(stream.readline())
            status = header.get("status")
            if type(status) is int:
                key = str(status)
                counts[key] = counts.get(key, 0) + 1
        attempts.append({"attempt": number, "status": verdict.get("status"), "outcome": verdict.get("outcome"),
                         "http_status_counts": counts, "verdict_file": str(verdict_file)})
    return {"attempt_count": len(attempts), "final_attempt": attempts[-1]["attempt"] if attempts else None,
            "attempts": attempts}


def regression_verdict(directory, expected, runner_exit):
    directory = Path(directory)
    if not (directory / "report.json").is_file() or not (directory / "run-verdict.json").is_file():
        return result(INCONCLUSIVE, "runner report or run-verdict is missing")
    rows = read_json(directory / "report.json").get("rows", [])
    run_verdict = read_json(directory / "run-verdict.json")
    statuses = {row["id"]: row.get("status") for row in rows}
    cases = {name: regression_attempts(directory / name.lower()) for name in expected}
    files = {name: Path(case["attempts"][-1]["verdict_file"]) if case["attempts"] else directory / name.lower() / "verdict.json"
             for name, case in cases.items()}
    observations, native_cases = {}, {}
    for name, model in RESPONSES_CASES.items():
        name = name.upper()
        try:
            observations[name] = responses_observation(files[name].parent, model)
        except CaptureParseError as error:
            native_cases[name] = result(INCONCLUSIVE, str(error), upstream_status=statuses.get(name))
    for name, observation in observations.items():
        client_pair = observation["client_search_declared"] and bool(observation["client_search_pairs"])
        verified = statuses.get(name) == "PASS" and observation["defer_loading_true"] and client_pair
        reason = "parsed deferred tool field and source-attributed client search pair" if verified else "parsed native-search evidence or upstream PASS is missing"
        if client_pair and not observation["defer_loading_true"]:
            reason = "vacuous upstream predicate"
        native_cases[name] = result(VERIFIED if verified else NOT_VERIFIED, reason,
                                    upstream_status=statuses.get(name), observation=observation)
    checks = {
        "exact_roster": [row.get("id") for row in rows] == sorted(expected),
        "all_nine_PASS": len(rows) == 9 and all(status == "PASS" for status in statuses.values()),
        "per_case_verdicts_PASS": all(path.is_file() and read_json(path).get("case_id") == name and read_json(path).get("status") == "PASS" for name, path in files.items()),
        "final_attempts_match_report": all(case["attempts"] and case["attempts"][-1]["status"] == statuses.get(name) for name, case in cases.items()),
        "run_verdict_exit_zero": run_verdict.get("exit_code") == 0 and run_verdict.get("status") == "PASS",
        "run_verdict_counts": run_verdict.get("rows_total") == 9 and run_verdict.get("rows_pass") == 9,
        "runner_exit_zero": runner_exit == 0,
        "parsed_native_deferral": all(observation["defer_loading_true"] for observation in observations.values()),
        "parsed_client_search_pairs": all(observation["client_search_declared"] and observation["client_search_pairs"] for observation in observations.values()),
    }
    if len(observations) != len(RESPONSES_CASES):
        for key in ("parsed_native_deferral", "parsed_client_search_pairs"):
            if checks[key]:
                checks[key] = None
    verified = all(checks.values())
    verdict = VERIFIED if verified else NOT_VERIFIED
    reason = "all nine regression cases PASS with parsed native-search evidence" if verified else "nine-case regression predicate failed"
    if all(value is not False for value in checks.values()) and any(case["verdict"] == INCONCLUSIVE for case in native_cases.values()):
        verdict, reason = INCONCLUSIVE, "captured native-search evidence could not be parsed"
    if not verified and any(case["reason"] == "vacuous upstream predicate" for case in native_cases.values()):
        reason = "vacuous upstream predicate"
    return result(verdict, reason,
                  checks=checks, rows=statuses, cases=cases, retried_cases=[name for name, case in cases.items() if case["attempt_count"] > 1],
                  native_cases=native_cases, runner_exit_code=runner_exit, run_verdict=run_verdict, evidence=str(directory))


def bind_case(case, cwd):
    case["cwd"] = str(cwd)
    patch = case.setdefault("config_patch", {})
    if any(key.startswith("mcp_servers/refprobe/") for key in patch):
        patch["mcp_servers/refprobe/command"] = str(SKILL / "fixtures/refprobe_mcp.py")
    return case


def carry_smokes(source, state, bindings, output):
    source = Path(source).resolve(strict=True)
    if EVIDENCE_ROOT not in source.parents:
        raise ValueError("smoke recovery must use this host's durable verification receipts")
    prior = read_json(source / "summary.json")
    if prior["identity"]["binary_sha256"] != state["binary_sha256"] or prior["identity"]["version"] != state["version"] or prior["identity"]["source_config_sha256"] != state["source_config_sha256"] or prior["effective_config_sha256"] != digest(Path(state["evidence"]) / "seed.toml"):
        raise ValueError("smoke recovery binary/config identity mismatch")
    roster = read_json(source / "roster.json")
    if roster["private_override"] or roster["runner_sha256"] != digest(Path(state["redteam_root"]) / "run.py"):
        raise ValueError("smoke recovery runner or private override mismatch")
    old_bindings = {item["id"]: item for item in roster["cases"]}
    rows = {row["id"]: row for row in read_json(source / "redteam/report.json")["rows"]}
    protected = read_json(source / "artifact-survival.json")["files"]
    carried = {}
    for binding in bindings[:5]:
        name = binding["id"]
        if binding["driver"] != "headless" or old_bindings[name]["sha256"] != binding["sha256"] or old_bindings[name]["config_patch"] != binding["config_patch"]:
            raise ValueError("smoke recovery case input mismatch")
        row = rows[name]
        path = source / "redteam" / name.lower()
        verdict = read_json(path / "verdict.json")
        if row["status"] != "PASS" or verdict["status"] != "PASS" or verdict["case_id"] != name:
            raise ValueError("only completed PASS smoke controls may be recovered")
        prefix = "redteam/" + name.lower() + "/"
        hashes = {rel: value for rel, value in protected.items() if rel.startswith(prefix)}
        if not hashes or any(not (source / rel).is_file() or digest(source / rel) != value for rel, value in hashes.items()):
            raise ValueError("smoke recovery artifacts changed or are missing")
        shutil.copytree(path, output / name.lower())
        carried[name] = {**row, "run_dir": str(output / name.lower()), "recovered_from": str(path)}
    write_json(Path(state["evidence"]) / "smoke-carry.json", {"source": str(source), "source_summary_sha256": digest(source / "summary.json"),
                                                             "cases": list(carried), "source_POSTs": sum(row["model_calls"] for row in carried.values())})
    private_write(Path(state["evidence"]) / "carry-source-commands.json", (source / "commands.json").read_bytes())
    return carried


def run_regression(state, args, budget, commands, selector_only=False):
    run = Path(state["evidence"])
    root = Path(state["redteam_root"])
    if state["environment"]["regression_cases"] != list(ROSTER):
        raise ValueError("profile regression roster differs from the exact nine cases")
    names = [SELECTOR_CASE] if selector_only else list(ROSTER)
    cases = [read_json(root / "cases" / (name + ".json")) for name in names]
    override = read_json(args.config_patch) if args.config_patch else {}
    if not isinstance(override, dict) or any(not re.fullmatch(r"model/[^/]+/(supports_search_tool|tool_search_variants|deferred_tools|server_tools|reasoning_effort|max_completion_tokens)", key) for key in override):
        raise ValueError("config patch must contain supported public model/row/field keys")
    if Redactor().scrub(json.dumps(override)) != json.dumps(override).encode():
        raise ValueError("config patch contains credential material")
    bindings = []
    for name, case in zip(names, cases):
        bind_case(case, Path(state["temp_root"]) / "work")
        patch = case["config_patch"]
        patch.update(override)
        bindings.append({"file": str(root / "cases" / (name + ".json")), "sha256": digest(root / "cases" / (name + ".json")),
                         "id": case["id"], "model": case["model"], "driver": case["driver"], "config_patch": patch})
    write_json(run / "roster.json", {"cases": bindings, "runner": str(root / "run.py"), "runner_sha256": digest(root / "run.py"),
                                    "adapter_changes": ["owned cwd", "bundled inert refprobe", "isolated HOME and trust", "shared forwarding cap", "native file copies", "stop after first non-PASS"],
                                    "private_override": override})
    seed = read_json(run / "seed.json")
    tested_rows = {case["model"]: seed["model"].get(case["model"]) for case in cases}
    write_json(run / "rows-under-test.json", tested_rows)
    if any(row is None or urlsplit(row["base_url"]).hostname != "llm-proxy-api.ai.eng.netapp.com" for row in tested_rows.values()):
        raise ValueError("a requested regression row is missing or is not on the NetApp proxy; no live calls made")
    maximum = min(args.max_posts, budget.limit - budget.read()["used"])
    if maximum <= 0:
        return result(INCONCLUSIVE, "shared unit POST budget exhausted"), cases
    rt = reused.load_runner(root)
    for case in cases:
        for value in case["config_patch"].values():
            rt._toml_scalar(value)
    output = run / "redteam"
    output.mkdir(mode=0o700)
    original_env, original_copy, original_run = rt.build_env, rt._copy_session_evidence, rt.run_case
    original_session = rt.AcpSession
    if args.resume_smokes_from and (selector_only or override):
        raise ValueError("smoke recovery is only for unmodified C10 baseline inputs")
    carried = carry_smokes(args.resume_smokes_from, state, bindings, output) if args.resume_smokes_from else {}
    snapshots, configs = [], []
    stopped = False

    def isolated_env(home, extra_unset=None, credential_names=None):
        env = original_env(home, extra_unset, credential_names)
        for name in ("os-home", "tmp"):
            (Path(home) / name).mkdir(mode=0o700, exist_ok=True)
        env.update(HOME=str(Path(home) / "os-home"), TMPDIR=str(Path(home) / "tmp"),
                   CARGO_HOME=state["cargo_home"], RUSTUP_HOME=state["rustup_home"],
                   GROK_EXTRA_CA_BUNDLE=state["ca_path"], SSL_CERT_FILE=state["ca_path"], PYTHONDONTWRITEBYTECODE="1")
        return env

    class Session(original_session):
        def start(self):
            super().start()
            reply, stop = self.prompt("/always-approve on", timeout=30)
            write_json(Path(self.home).parent / "approval.json", {"command": "/always-approve on", "reply": reply, "stop": stop})
            if "error" in reply:
                raise ValueError("inert-fixture ACP approval setup failed")

    def copy_session(home, ctx, run_dir):
        original_copy(home, ctx, run_dir)
        if ctx.session_dir and Path(ctx.session_dir).is_dir():
            copied = copy_native(Path(ctx.session_dir), Path(run_dir) / "session")
            snapshots.extend(copied)
            write_json(Path(run_dir) / "native-copy-receipt.json", copied)
        config_path = Path(home.home) / "config.toml"
        if config_path.is_file():
            target = Path(run_dir) / "effective-config.toml"
            private_write(target, config_path.read_bytes())
            config = __import__("tomllib").loads(target.read_text())
            configs.append({"case": Path(run_dir).name, "file": str(target), "sha256": digest(target), "rows": config.get("model", {})})

    def run_case(case, runner_args, runner_budget):
        nonlocal stopped
        if case["id"] in carried:
            return carried[case["id"]]
        if stopped:
            row = rt._skip_row(case, "stopped after earlier non-PASS; not verified")
            path = output / case["id"].lower()
            path.mkdir(mode=0o700, exist_ok=True)
            rt._skip_verdict(str(path), case, row, rt.CaseCtx(), runner_args)
            return row
        row = original_run(case, runner_args, runner_budget)
        stopped = row.get("status") != "PASS"
        return row

    rt.build_env, rt._copy_session_evidence, rt.run_case = isolated_env, copy_session, run_case
    rt.AcpSession = Session
    rt.load_cases = lambda _args: cases
    with Capture(run / "wire", state["routes"], state["catalogue_origin"], state["ca_path"], max_posts=maximum, timeout=args.timeout) as capture:
        capture.opener = budget.wrap(capture.opener)
        config = reused.bind_capture(state, capture.port)
        private_write(run / "transport-config.toml", toml_text(config))
        argv = ["--bin", state["binary"], "--budget", str(maximum), "--live-home", str(Path(state["temp_root"]) / "grok-home"), "--out", str(output), "--keep-home"]
        try:
            with (output / "runner-output.txt").open("w") as stream, redirect_stdout(stream), command_receipts(commands):
                code = rt.main(argv)
        finally:
            rt.build_env, rt._copy_session_evidence, rt.run_case = original_env, original_copy, original_run
            rt.AcpSession = original_session
            write_json(run / "native-snapshots.json", snapshots)
            write_json(run / "effective-configs.json", configs)
        commands.append({"argv": [sys.executable, str(root / "run.py"), *argv], "exit_code": code, "invocation": "imported main with documented adapters"})
    scrub_tree(output)
    if selector_only:
        return result(INCONCLUSIVE, "C10 not selected; only the C1 Messages observation case ran", runner_exit_code=code), cases
    return regression_verdict(output, [case["id"] for case in cases], code), cases


def doctor_verdict(state, source_commit, observation, doctor):
    checks = {
        "identity_and_isolation": doctor.get("status") == "OFFLINE-PASS",
        "version_stamp_matches_source": bool(re.search(r"\(([0-9a-f]{7,40})\)$", state["version"])) and source_commit.startswith(re.search(r"\(([0-9a-f]{7,40})\)$", state["version"]).group(1)),
        "intended_Messages_row": observation.get("row") == state["environment"]["roles"]["messages_search"],
    }
    if not all(checks.values()):
        return result(NOT_VERIFIED, "binary/source pairing, isolation, or intended row failed doctor", checks=checks, observation=observation)
    selection = observation.get("selection", "Unknown")
    verdict = VERIFIED if selection == "Selected" else NOT_VERIFIED if selection == "Inactive" else INCONCLUSIVE
    return result(verdict, "Selector " + selection + ". " + observation["reason"], checks=checks, selection=selection,
                  source_commit=source_commit, binary=state["binary"], binary_sha256=state["binary_sha256"], version=state["version"],
                  effective_config_sha256=digest(Path(state["evidence"]) / "seed.toml"), observation=observation)


def cleanup_run(run, state):
    snapshots = []
    homes = sorted((run / "redteam").glob("*/home"))
    for home in homes:
        if home.is_symlink():
            raise ValueError("refusing cleanup of a symlinked case home")
        for session in sorted((home / "sessions").glob("*/*")):
            if session.is_dir():
                destination = run / "sessions" / home.parent.name / session.relative_to(home / "sessions")
                snapshots.extend(copy_native(session, destination))
    write_json(run / "cleanup-native-snapshots.json", snapshots)
    scrub_tree(run)
    protected = {str(path.relative_to(run)): digest(path) for path in run.rglob("*")
                 if path.is_file() and not path.is_symlink() and "home" not in path.relative_to(run).parts
                 and path.name not in ("state.json", "cleanup.json", "last-config.toml")}
    for home in homes:
        shutil.rmtree(home)
    with (run / "cleanup-output.txt").open("w") as output, redirect_stdout(output):
        code = reused.cleanup(SimpleNamespace(run=str(run)))
    intact = all((run / name).is_file() and digest(run / name) == value for name, value in protected.items())
    write_json(run / "artifact-survival.json", {"files": protected, "hashes_match_after_cleanup": intact, "cleanup_exit_code": code})
    if code or not intact:
        raise ValueError("cleanup or artifact survival failed")


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description="Observe native playback and run the exact live nine-case control. Never build.")
    parser.add_argument("--checks", default="C1,C10", help="C1..C10 or standalone saved-evidence C4-trace; C2..C9 remain unbuilt")
    parser.add_argument("--source-commit", help="required for live checks; commit printed in the binary's version stamp")
    parser.add_argument("--evidence-run", type=Path, help="read-only saved U1 run for C4-trace")
    parser.add_argument("--trace-file", type=Path, help="one captured or labeled synthetic abstract trace for C4-trace")
    parser.add_argument("--trace-mode", choices=("constInactive", "constSelected", "perRow"), default="constInactive")
    parser.add_argument("--trace-cut", choices=("leave", "rewrite", "refuse", "demote"), default="demote")
    parser.add_argument("--binary")
    parser.add_argument("--config")
    parser.add_argument("--profile", default=str(SKILL / "profiles/proxy-palanisd-mac-1/profile.json"))
    parser.add_argument("--expected-version")
    parser.add_argument("--expected-sha256")
    parser.add_argument("--redteam-root")
    parser.add_argument("--config-patch", type=Path, help="private JSON public row overrides, applied after case patches")
    parser.add_argument("--resume-smokes-from", type=Path, help="recover only the first five matching completed PASS controls from a failed C10 run")
    parser.add_argument("--budget-id", default="U1", help="shared unit ledger; reuse the same ID for every arm")
    parser.add_argument("--unit-post-cap", type=int, default=POST_LIMIT, help="explicit cumulative cap; a custom value requires a matching recorded ledger ruling")
    parser.add_argument("--max-posts", type=int, default=POST_LIMIT, help="additional per-run limit, never raises the unit cap")
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--label", default="run")
    args = parser.parse_args()
    selected = args.checks.split(",")
    allowed = {f"C{index}" for index in range(1, 11)} | {"C4-trace"}
    if not selected or len(set(selected)) != len(selected) or any(check not in allowed for check in selected):
        parser.error("select distinct C1..C10 checks or standalone C4-trace")
    if "C4-trace" in selected:
        if selected != ["C4-trace"] or bool(args.evidence_run) == bool(args.trace_file):
            parser.error("C4-trace requires exactly one of --evidence-run and --trace-file, and no live checks")
        try:
            check = trace_check(args.evidence_run, args.trace_mode, args.trace_cut) if args.evidence_run else trace_verdict(
                read_json(args.trace_file), args.trace_mode, args.trace_cut)
        except (OSError, ValueError, KeyError, TypeError) as error:
            check = result(INCONCLUSIVE, "trace input could not be read", error_category=type(error).__name__)
        code = 0 if check["verdict"] == VERIFIED else 1
        print(json.dumps({"verdict": check["verdict"], "checks": {"C4-trace": check}, "forwarded_POSTs": 0, "exit_code": code}))
        return code
    if args.evidence_run or args.trace_file or not args.source_commit:
        parser.error("live checks require --source-commit; saved-evidence inputs require C4-trace")
    if args.unit_post_cap <= 0 or not 0 < args.max_posts <= min(POST_LIMIT, args.unit_post_cap) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,24}", args.budget_id) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,24}", args.label):
        parser.error("invalid unit label or POST cap")
    run_id = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ") + "-" + args.label
    EVIDENCE_ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    run = EVIDENCE_ROOT / run_id
    commands, state = [], None
    checks = {check: result(INCONCLUSIVE, "check is not built in U1" if check not in ("C1", "C10") else "check did not complete") for check in selected}
    summary = {"schema_version": 1, "run_id": run_id, "evidence": str(run), "real_HOME": str(REAL_HOME),
               "maximum_forwarded_POSTs": args.unit_post_cap, "selected_checks": selected, "checks": checks, "source_commit_requested": args.source_commit,
               "entrypoint": [sys.executable, str(Path(__file__).resolve()), *sys.argv[1:]]}
    budget = ForwardedBudget(EVIDENCE_ROOT / "budgets" / (args.budget_id + ".json"), run_id, unit_cap=args.unit_post_cap)
    summary["budget_before"] = budget.read()
    original_profile = reused.load_profile
    environment = load_profile(args.profile)
    if args.expected_sha256:
        environment["expected_binary_sha256"] = args.expected_sha256
    reused.load_profile = lambda _selected: environment
    init = SimpleNamespace(profile=args.profile, name=run_id, evidence_dir=str(EVIDENCE_ROOT), binary=args.binary,
                           config=args.config or str(REAL_HOME / ".grok/config.toml"), ca=None, expected_version=args.expected_version,
                           redteam_root=args.redteam_root, temp_parent=None, fixture="none", scenario="default", allow_unverified=False,
                           baked=False, without_code_execution=None)
    try:
        with command_receipts(commands), redirect_stdout(__import__("io").StringIO()):
            reused.initialize(init)
        state = reused.state_for(run)
        summary["identity"] = {key: state[key] for key in ("binary", "binary_sha256", "version", "source_config", "source_config_sha256", "ca_sha256")}
        summary["effective_config_sha256"] = digest(run / "seed.toml")
        summary["skill_files_sha256"] = {str(path.relative_to(SKILL)): digest(path) for path in SKILL.rglob("*") if path.is_file()}
        with (run / "doctor-output.txt").open("w") as output, redirect_stdout(output), command_receipts(commands):
            reused.doctor(SimpleNamespace(run=str(run), offline=True))
        doctor = read_json(run / "doctor.json")
        with command_receipts(commands):
            source_commit = subprocess.check_output(["git", "-C", str(SKILL.parents[2]), "rev-parse", args.source_commit + "^{commit}"], text=True, timeout=15).strip()
            summary["source_commit"] = source_commit
            summary["source_tree"] = subprocess.check_output(["git", "-C", str(SKILL.parents[2]), "rev-parse", source_commit + "^{tree}"], text=True, timeout=15).strip()
            summary["skill_git_head"] = subprocess.check_output(["git", "-C", str(SKILL.parents[2]), "rev-parse", "HEAD"], text=True, timeout=15).strip()
        stamp = re.search(r"\(([0-9a-f]{7,40})\)$", state["version"])
        summary["source_stamp_matches"] = bool(stamp and source_commit.startswith(stamp.group(1)))
        if doctor.get("status") != "OFFLINE-PASS" or not summary["source_stamp_matches"]:
            if "C1" in selected:
                checks["C1"] = result(NOT_VERIFIED, "doctor identity, source stamp, or isolation preflight failed")
            raise ValueError("doctor preflight failed; no live calls made")
        if "C1" in selected or "C10" in selected:
            disk_check(run)
            control, cases = run_regression(state, args, budget, commands, selector_only="C10" not in selected)
            if "C10" in selected:
                checks["C10"] = control
            if "C1" in selected:
                case = next(case for case in cases if case["id"].lower() == SELECTOR_CASE)
                observation = native_observation(run / "redteam" / SELECTOR_CASE, environment["roles"]["messages_search"], case["steps"][1]["prompt"])
                checks["C1"] = doctor_verdict(state, source_commit, observation, doctor)
    except Exception as error:
        run.mkdir(mode=0o700, parents=True, exist_ok=True)
        summary["error"] = Redactor().scrub(str(error)).decode()
        summary["error_category"] = type(error).__name__
    finally:
        reused.load_profile = original_profile
        run.mkdir(mode=0o700, parents=True, exist_ok=True)
        try:
            if state is None and (run / "state.json").is_file():
                state = reused.state_for(run)
            if state:
                cleanup_run(run, state)
        except Exception as error:
            summary["cleanup_error"] = Redactor().scrub(str(error)).decode()
            checks = {check: result(INCONCLUSIVE, "cleanup or evidence preservation failed", prior=value) for check, value in checks.items()}
        summary["checks"] = checks
        summary["budget_after"] = budget.read()
        summary["forwarded_POSTs"] = summary["budget_after"]["runs"].get(run_id, 0)
        summary["verdict"] = overall(checks)
        summary["exit_code"] = 0 if summary["verdict"] == VERIFIED else 1
        write_json(run / "commands.json", commands)
        for check, value in checks.items():
            write_json(run / "checks" / (check + ".json"), value)
        write_json(run / "summary.json", summary)
        scrub_tree(run)
        try:
            scan = sweep([run], environment["required_credentials"])
        except ValueError as error:
            scan = {"hit_files": [], "inconclusive_reason": str(error)}
        write_json(run / "credential-sweep.json", scan)
        if scan["hit_files"] or scan.get("inconclusive_reason"):
            checks = {check: result(INCONCLUSIVE, "credential sweep did not certify the evidence", prior=value) for check, value in checks.items()}
            summary.update(checks=checks, verdict=INCONCLUSIVE, exit_code=1, credential_sweep_failed=True)
            for check, value in checks.items():
                write_json(run / "checks" / (check + ".json"), value)
            write_json(run / "summary.json", summary)
        for path in (EVIDENCE_ROOT, run, *run.rglob("*")):
            if not path.is_symlink():
                path.chmod(0o700 if path.is_dir() else 0o600)
    print(json.dumps({"verdict": summary["verdict"], "checks": {check: value["verdict"] for check, value in checks.items()},
                      "forwarded_POSTs": summary["forwarded_POSTs"], "evidence": str(run), "exit_code": summary["exit_code"]}))
    return summary["exit_code"]


if __name__ == "__main__":
    raise SystemExit(main())
