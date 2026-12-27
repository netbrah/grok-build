#!/usr/bin/env python3
"""Checkpointed text-only ACP catalog matrix. Only run/repeat --live may infer."""
import argparse
import collections
import contextlib
import copy
import fcntl
import hashlib
import importlib.util
import json
import multiprocessing
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import sys
import time
import types
import uuid

HERE = Path(__file__).resolve().parent
BACKENDS = {"responses", "messages", "chat_completions"}
PAIR_KINDS = {"pair", "gateway_pair"}
TRANSPORT = {"name": "identity_encoding", "request_headers": {"Accept-Encoding": "identity"},
             "accepted_response_encodings": [None, "identity"]}
STORAGE = {"min_free_bytes": 8 * 1024 ** 3, "active_worker_reserve": 128 * 1024 ** 2,
           "checkpoint_reserve": 64 * 1024 ** 2}
SUFFIXES = {"responses": "/responses", "messages": "/messages",
            "chat_completions": "/chat/completions"}
PROMPTS = (
    "Do not use any tools. Reply with the capital of France in one short sentence.",
    "Do not use any tools. Mentally check 17 * 19 and give the result with a brief explanation.",
    "Do not use any tools. Recall the city and arithmetic result above, then check 23 * 7.",
    "Do not use any tools. Check both arithmetic results above and summarize in two sentences.",
)
LIMITS = {"case_posts": 12, "output_tokens": 4096, "turn_seconds": 180,
          "case_seconds": 600, "run_seconds": 32400}
RIG_STATUSES = {"invalid_route", "invalid_evidence", "secret_failure", "rig_error"}
TRANSIENT = {"auth", "rate_limit", "unavailable", "transport", "timeout", "cancelled"}
KEY_PATTERN = re.compile(r"sk-[a-z0-9]{16,}", re.I)
DENY_SCRIPT = '''import json, pathlib, sys
sys.stdin.read()
with (pathlib.Path(__file__).parent / "denied-tools.txt").open("a") as f:
    f.write("denied\\n")
print(json.dumps({"decision": "deny", "reason": "Text-only matrix forbids tool execution"}))
'''


class MatrixError(Exception):
    """Only fixed, credential-free diagnostic codes cross the CLI boundary."""
    def __init__(self, code, file_category=None):
        super().__init__(code)
        self.code = code
        self.file_category = file_category


class CaseCancelled(Exception):
    pass


def encoded(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()


def digest(value):
    return hashlib.sha256(encoded(value)).hexdigest()


def file_hash(path):
    h = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def atomic_json(path, value):
    path = Path(path)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    temporary = path.with_name(path.name + "." + uuid.uuid4().hex + ".tmp")
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as stream:
        stream.write(encoded(value) + b"\n")
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(temporary, path)
    directory = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def read_json(path):
    def unique(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise MatrixError("duplicate_json_key")
            result[key] = value
        return result
    try:
        return json.loads(Path(path).read_text(), object_pairs_hook=unique)
    except (ValueError, OSError) as exc:
        raise MatrixError("invalid_json_file") from exc


def private_root(path, create=False):
    path = Path(path).expanduser().absolute()
    if path.is_symlink():
        raise MatrixError("symlink_output_root")
    path = path.resolve()
    if create:
        path.mkdir(mode=0o700, parents=True, exist_ok=False)
    if not path.is_dir() or path.stat().st_mode & 0o077:
        raise MatrixError("output_root_must_be_private")
    return path


def case_id(kind, source, target):
    return kind + "-" + digest([kind, source, target])[:24]


def spread_profiles(profiles, model_rows):
    buckets = {}
    for profile in sorted(profiles, key=lambda p: p["profile_id"]):
        family = model_rows.get(profile["profile_id"], {}).get("model_family")
        if not family:
            family = "+".join(profile.get("native_backend", {}).get("upstream_adapters", [])) or "unknown"
        buckets.setdefault(profile["provider"], {}).setdefault(family, collections.deque()).append(profile)
    providers = {}
    for provider, families in sorted(buckets.items()):
        providers[provider] = collections.deque(collections.deque(v) for _, v in sorted(families.items()))
    result = []
    while providers:
        for provider in list(providers):
            families = providers[provider]
            family = families.popleft()
            result.append(family.popleft())
            if family:
                families.append(family)
            if not families:
                del providers[provider]
    return result


def build_plan(catalog, pins, config_projection=None, limits=None, min_free_bytes=STORAGE["min_free_bytes"]):
    if type(min_free_bytes) is not int or min_free_bytes < 1:
        raise MatrixError("invalid_storage_floor")
    limits = {**LIMITS, **(limits or {})}
    for key, ceiling in LIMITS.items():
        value = limits[key]
        maximum = 16 if key == "case_posts" else ceiling
        if type(value) is not int or not 0 < value <= maximum:
            raise MatrixError("invalid_" + key)
    profiles = catalog.get("profiles", [])
    inventory = profiles + catalog.get("excluded_nontext", []) + catalog.get("unclassified", [])
    ids, identities = set(), set()
    for profile in inventory:
        identity = (profile.get("provider"), profile.get("catalog_id"))
        pid = profile.get("profile_id")
        if not all(isinstance(s, str) and s for s in (*identity, pid)):
            raise MatrixError("missing_profile_identity")
        if pid in ids or identity in identities:
            raise MatrixError("duplicate_profile_identity")
        ids.add(pid)
        identities.add(identity)
    if not profiles:
        raise MatrixError("empty_conversational_catalog")
    rows = {}
    configured = (config_projection or {}).get("model_profiles", {})
    for profile in profiles:
        if profile.get("modality", {}).get("classification") != "conversational":
            raise MatrixError("unclassified_profile_in_matrix")
        backend = profile.get("api_backend")
        if backend is not None and backend not in BACKENDS:
            raise MatrixError("unsupported_wire")
        if profile.get("control_profile", {}).get("store") is not False:
            raise MatrixError("store_false_required")
        for key in ("wire_model_id", "base_url", "credential_env"):
            if not isinstance(profile.get(key), str) or not profile[key]:
                raise MatrixError("missing_profile_route")
        if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", profile["credential_env"]):
            raise MatrixError("invalid_credential_name")
        row = copy.deepcopy(configured.get(profile.get("config_slug"), {}))
        endpoints = (config_projection or {}).get("endpoints", {})
        if row and ((row.get("base_url") or endpoints.get("models_base_url")) != profile["base_url"] or
                    row.get("model", profile["config_slug"]) != profile["wire_model_id"] or
                    (row.get("api_backend") or endpoints.get("default_api_backend")) != backend):
            raise MatrixError("exact_config_profile_mismatch")
        if any(row.get(k) for k in ("api_key", "headers", "model_provider", "mtls_cert_dir", "query_params", "variants")):
            raise MatrixError("unsupported_profile_configuration")
        rows[profile["profile_id"]] = row
    ordered = spread_profiles(profiles, rows)
    cases, variants = [], {}
    def add(kind, source, target, **extra):
        cases.append({"case_id": case_id(kind, source, target), "kind": kind,
                      "source": source, "target": target, **extra})
    for profile in ordered:
        pid = profile["profile_id"]
        add("native", pid, pid, wire=profile["api_backend"],
            blocked_reason="native_wire_unknown" if profile["api_backend"] is None else None)
    for profile in ordered:
        fallback = profile.get("control_profile", {}).get("fallback_candidate")
        if profile["api_backend"] is None and fallback:
            if fallback.get("api_backend") != "chat_completions":
                raise MatrixError("unsupported_diagnostic_wire")
            add("diagnostic", profile["profile_id"], profile["profile_id"],
                wire="chat_completions", variant="advertised_chat_diagnostic_not_native",
                fallback_evidence=copy.deepcopy(fallback))
            pid = profile["profile_id"]
            variants[pid] = {"variant_id": pid + "::verified_gateway_chat_profile", "profile_id": pid,
                             "api_backend": "chat_completions", "native_backend": None,
                             "control_case_id": case_id("diagnostic", pid, pid),
                             "qualification": "two_usable_diagnostic_main_turns"}
    seen = set()
    for offset in range(1, len(ordered) + 1):
        for index, source in enumerate(ordered):
            target = ordered[(index + offset) % len(ordered)]
            for a, b in ((source, target), (target, source)):
                pair = (a["profile_id"], b["profile_id"])
                if pair not in seen:
                    seen.add(pair)
                    add("pair", *pair, switch="explicit_idle_set_model")
    by_id = {p["profile_id"]: p for p in profiles}
    for original in list(cases):
        pids = (original["source"], original["target"])
        if (original["kind"] == "pair" and any(pid in variants for pid in pids)
                and all(by_id[pid]["api_backend"] is not None or pid in variants for pid in pids)):
            add("gateway_pair", *pids, switch="explicit_idle_set_model", origin_pair_id=original["case_id"],
                profile_variants={pid: variants[pid]["variant_id"] for pid in pids if pid in variants})
    plan = {"schema_version": 2, "pins": pins, "limits": limits, "prompts": list(PROMPTS),
            "transport": copy.deepcopy(TRANSPORT), "storage": {**STORAGE, "min_free_bytes": min_free_bytes},
            "gateway_variants": variants, "tool_policy": "owned_home_pretooluse_deny_all", "seed_reuse": False,
            "self_control": "four_turns_with_explicit_noop_set_model",
            "catalog": copy.deepcopy(catalog), "model_rows": rows, "cases": cases,
            "counts": {"profiles": len(profiles), "ordered_pairs": len(seen),
                       "native_controls": len(profiles),
                       "diagnostics": sum(c["kind"] == "diagnostic" for c in cases),
                       "gateway_variants": len(variants),
                       "gateway_pairs": sum(c["kind"] == "gateway_pair" for c in cases),
                       "excluded_nontext": len(catalog.get("excluded_nontext", [])),
                       "unclassified": len(catalog.get("unclassified", []))}}
    plan["plan_hash"] = digest(plan)
    return plan


def verify_plan(plan):
    if digest({k: v for k, v in plan.items() if k != "plan_hash"}) != plan.get("plan_hash"):
        raise MatrixError("plan_hash_mismatch")
    ids = [c["case_id"] for c in plan["cases"]]
    if len(ids) != len(set(ids)) or any(c["case_id"] != case_id(c["kind"], c["source"], c["target"])
                                       for c in plan["cases"]):
        raise MatrixError("invalid_case_identity")
    for pin in plan["pins"].values():
        path = Path(pin["path"])
        if not path.is_file() or file_hash(path) != pin["sha256"]:
            raise MatrixError("resume_pin_mismatch")


@contextlib.contextmanager
def run_lock(root):
    with (root / "run.lock").open("a+b") as stream:
        try:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise MatrixError("another_coordinator_owns_run") from exc
        yield


class Ledger:
    def __init__(self, root, plan):
        self.root, self.plan = Path(root), plan
        self.cases = {c["case_id"]: c for c in plan["cases"]}
        self.path = self.root / "state.json"
        self.journal = self.root / "attempts.jsonl"
        old = read_json(self.path) if self.path.exists() else {}
        if old and (old.get("plan_hash") != plan["plan_hash"] or
                    set(old.get("rows", {})) != set(self.cases)):
            raise MatrixError("ledger_case_identity_mismatch")
        self.state = {"plan_hash": plan["plan_hash"], "batch": old.get("batch", {"status": "planned"}),
                      "backoff": old.get("backoff", {}), "rows": {
                          cid: {"status": "planned", "attempts": []} for cid in self.cases}}
        self.tail = "0" * 64
        if self.journal.exists():
            data = self.journal.read_bytes()
            if data and not data.endswith(b"\n"):
                valid, _, partial = data.rpartition(b"\n")
                atomic_json(self.root / ("interrupted-journal-" + uuid.uuid4().hex + ".json"),
                            {"tail_hex": partial.hex()})
                with self.journal.open("r+b") as stream:
                    stream.truncate(len(valid) + (1 if valid else 0))
                    stream.flush()
                    os.fsync(stream.fileno())
                data = valid
            for line in data.splitlines():
                try:
                    event = json.loads(line)
                except ValueError as exc:
                    raise MatrixError("invalid_attempt_journal") from exc
                claimed = event.pop("event_hash", None)
                if (event.get("previous") != self.tail or event.get("plan_hash") != plan["plan_hash"]
                        or digest(event) != claimed):
                    raise MatrixError("attempt_journal_checksum_mismatch")
                self.tail = claimed
                self._apply(event)
        self.save()

    def _apply(self, event):
        cid = event.get("case_id")
        if cid not in self.cases:
            raise MatrixError("unknown_journal_case")
        row = self.state["rows"][cid]
        action = event["action"]
        if action == "started":
            aid = event["attempt_id"]
            if aid in row["attempts"] or row["status"] == "running":
                raise MatrixError("duplicate_attempt_identity")
            if file_hash(self.attempt_path(aid) / "source.json") != event.get("source_sha256"):
                raise MatrixError("attempt_source_checksum_mismatch")
            row.update(status="running", started_at=event["time"], reserved_posts=event["reserved_posts"])
            row["attempts"].append(aid)
        elif action == "finished":
            if row["status"] != "running" or not row["attempts"] or row["attempts"][-1] != event["attempt_id"]:
                raise MatrixError("unpaired_finished_attempt")
            result_path = self.attempt_path(event["attempt_id"]) / "result.json"
            if not result_path.exists() or file_hash(result_path) != event["result_sha256"]:
                raise MatrixError("attempt_result_checksum_mismatch")
            result = read_json(result_path)
            if result.get("case_id") != cid or result.get("attempt_id") != event["attempt_id"]:
                raise MatrixError("attempt_result_identity_mismatch")
            retry_pending = bool(result.get("retry_pending"))
            counts = row.setdefault("cluster_attempt_counts", {})
            if not retry_pending:
                if not row.get("baseline_attempt"):
                    row.update(baseline_attempt=event["attempt_id"], baseline_status=result["status"],
                               baseline_repeat_candidate=bool(result.get("repeat_candidate")),
                               baseline_quarantine_until=result.get("quarantine_until", 0))
                row["counted_attempts"] = row.get("counted_attempts", 0) + 1
                for cluster in set(result.get("clusters", [])):
                    counts[cluster] = counts.get(cluster, 0) + 1
                if result["status"] != "completed" and not row.get("first_failure"):
                    row["first_failure"] = result["status"]
            row["repeatable_clusters"] = sorted(k for k, count in counts.items() if count >= 3)
            row.update(status="planned" if retry_pending else row.get("first_failure", result["status"]),
                       latest_status=result["status"], latest_result_sha256=event["result_sha256"],
                       latest_result=event["attempt_id"], history_eligible=bool(result.get("history_eligible")),
                       retry_pending=retry_pending)
        elif action == "blocked":
            if row["attempts"] or row["status"] != "planned":
                raise MatrixError("invalid_native_block_transition")
            row.update(status="blocked_native", reasons=event["reasons"])
        else:
            raise MatrixError("unknown_journal_action")

    def event(self, action, cid, **fields):
        event = {"action": action, "case_id": cid, "time": time.time(), "previous": self.tail,
                 "plan_hash": self.plan["plan_hash"], **fields}
        event["event_hash"] = digest(event)
        with self.journal.open("ab") as stream:
            os.chmod(self.journal, 0o600)
            stream.write(encoded(event) + b"\n")
            stream.flush()
            os.fsync(stream.fileno())
        self.tail = event["event_hash"]
        self._apply(event)

    def save(self):
        atomic_json(self.path, self.state)

    def attempt_path(self, aid):
        return self.root / "attempts" / aid

    def required_controls(self, case):
        if case["kind"] not in PAIR_KINDS:
            return {}
        return {pid: (self.plan["gateway_variants"][pid]["control_case_id"]
                      if pid in case.get("profile_variants", {}) else case_id("native", pid, pid))
                for pid in dict.fromkeys((case["source"], case["target"]))}

    def control_basis(self, case):
        result = {}
        for pid, cid in self.required_controls(case).items():
            row = self.state["rows"][cid]
            result[pid] = {"control_case_id": cid, "attempt_id": row.get("latest_result"),
                           "result_sha256": row.get("latest_result_sha256"),
                           "history_eligible": bool(row.get("history_eligible")),
                           "variant_id": case.get("profile_variants", {}).get(pid)}
        return result

    def start(self, case, reserved_posts):
        cid = case["case_id"]
        aid = "%s-a%03d" % (cid, len(self.state["rows"][cid]["attempts"]) + 1)
        path = self.attempt_path(aid)
        path.mkdir(mode=0o700, parents=True, exist_ok=False)
        atomic_json(path / "source.json", {"case": case, "case_hash": digest(case),
                                          "plan_hash": self.plan["plan_hash"], "pins": self.plan["pins"],
                                          "control_basis": self.control_basis(case)})
        self.event("started", cid, attempt_id=aid, reserved_posts=reserved_posts,
                   source_sha256=file_hash(path / "source.json"))
        self.save()
        return aid, path

    def finish(self, case, aid, result):
        row = self.state["rows"][case["case_id"]]
        if row["status"] != "running" or not row["attempts"] or row["attempts"][-1] != aid:
            raise MatrixError("unpaired_finished_attempt")
        result = {**result, "case_id": case["case_id"], "attempt_id": aid,
                  "plan_hash": self.plan["plan_hash"], "source_checksum": file_hash(self.attempt_path(aid) / "source.json"),
                  "control_basis": read_json(self.attempt_path(aid) / "source.json")["control_basis"]}
        path = self.attempt_path(aid) / "result.json"
        if path.exists():
            if read_json(path) != result:
                raise MatrixError("attempt_result_is_immutable")
        else:
            atomic_json(path, result)
        self.event("finished", case["case_id"], attempt_id=aid, result_sha256=file_hash(path))
        self.save_case(case["case_id"])
        self.save()

    def save_case(self, cid):
        row = self.state["rows"][cid]
        atomic_json(self.root / "results" / (cid + ".json"), {"case_id": cid, "plan_hash": self.plan["plan_hash"], **row})

    def recover(self):
        for cid, row in list(self.state["rows"].items()):
            if row["status"] != "running":
                continue
            aid = row["attempts"][-1]
            path = self.attempt_path(aid) / "result.json"
            if not path.exists():
                path = self.attempt_path(aid) / "worker-result.json"
            if path.exists():
                result = read_json(path)
            else:
                result = {"status": "interrupted", "posts": None, "requests": [],
                          "request_count_unknown": True, "repeat_candidate": False,
                          "quarantine_until": row["started_at"] + self.plan["limits"]["case_seconds"] + 30}
            self.finish(self.cases[cid], aid, result)

    def mark_blocks(self, include_pairs=True):
        rows = self.state["rows"]
        changed = False
        for cid, case in self.cases.items():
            if rows[cid]["status"] != "planned":
                continue
            reasons = []
            if case.get("blocked_reason"):
                reasons = [{"profile_id": case["source"], "reason": case["blocked_reason"]}]
            elif include_pairs and case["kind"] in PAIR_KINDS:
                for pid, control in self.required_controls(case).items():
                    native = rows[control]
                    if native["status"] not in ("planned", "running") and not native.get("history_eligible"):
                        reasons.append({"profile_id": pid, "native_case": control,
                                        "reason": native["status"], "history_eligible": False,
                                        "native_reasons": native.get("reasons", []),
                                        "attempts": native["attempts"], "result_sha256": native.get("latest_result_sha256")})
            if reasons:
                self.event("blocked", cid, reasons=reasons)
                self.save_case(cid)
                changed = True
        if changed:
            self.save()

    def summary(self):
        return summarize_state(self.plan, self.state)


def redact(text, secrets=()):
    for secret in sorted({s for s in secrets if s}, key=len, reverse=True):
        text = text.replace(secret, "[REDACTED]").replace(json.dumps(secret)[1:-1], "[REDACTED]")
    return KEY_PATTERN.sub("[REDACTED]", text)


def error_metadata(error, secrets=(), path="$.error"):
    if not isinstance(error, dict):
        error = {"message": error} if isinstance(error, str) else {}
    code = error.get("code") if error.get("code") is not None else error.get("type")
    if type(code) is int:
        code_type = "integer"
    elif isinstance(code, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,79}", code) and redact(code, secrets) == code:
        code_type = "string"
    else:
        code, code_type = "unknown", "unknown"
    message = error.get("message", "")
    message = redact(message if isinstance(message, str) else "", secrets)
    message = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27,}", "<id>", message, flags=re.I)
    message = re.sub(r'"[^"\n]*"|\x27[^\x27\n]*\x27', "<quoted>", message)
    message = re.sub(r"\b\d+\b", "<n>", message)
    fields = sorted(k for k in error if k in {"message", "code", "type", "param", "detail"})
    return {"code": code, "code_type": code_type, "error_path": path,
            "template_sha256": digest(" ".join(message.split())),
            "field_paths": [path + "." + key for key in fields]}


def response_metadata(records, backend, known_models=(), secrets=()):
    if not records or type(records[0].get("status")) is not int:
        raise MatrixError("missing_response_status")
    status = records[0]["status"]
    headers = {k.lower(): v for k, v in records[0].get("headers", {}).items()}
    rejection = headers.get("x-provider-capture-rejection")
    errors, warnings, models, terminals = [], [], set(), []
    malformed, finish, done = False, False, False
    for record in records[1:]:
        frame = record.get("frame")
        if not isinstance(frame, str):
            raise MatrixError("invalid_capture_frame")
        text = frame.strip()
        if not text or text.startswith(":"):
            continue
        event_name = None
        if not text.startswith(("{", "[")):
            event_name = next((line[6:].strip() for line in frame.splitlines() if line.startswith("event:")), None)
            text = "\n".join(line[5:].lstrip() for line in frame.splitlines() if line.startswith("data:"))
            if not text:
                continue
        if text == "[DONE]":
            done = True
            continue
        try:
            value = json.loads(text)
        except ValueError:
            malformed = True
            continue
        if not isinstance(value, dict):
            malformed = True
            continue
        kind = value.get("type")
        if value.get("error"):
            errors.append(error_metadata(value["error"], secrets, "$.error"))
        elif kind == "error" or event_name == "error":
            errors.append(error_metadata(value, secrets, "$"))
        elif status >= 400 and ("code" in value or "message" in value):
            errors.append(error_metadata(value, secrets, "$"))
        if backend == "responses":
            lifecycle = {"response.created", "response.in_progress", "response.completed", "response.failed",
                         "response.incomplete", "response.cancelled"}
            response_value = value.get("response") if kind in lifecycle else None
            if isinstance(response_value, dict) and response_value.get("error"):
                errors.append(error_metadata(response_value["error"], secrets, "$.response.error"))
            if value.get("object") == "response" and value.get("status") in ("completed", "failed", "incomplete", "cancelled"):
                terminals.append(value["status"])
        if backend == "chat_completions":
            filters = value.get("prompt_filter_results", [])
            for index, item in enumerate(filters if isinstance(filters, list) else []):
                details = item
                for key in ("content_filter_results", "defender_for_ai", "details"):
                    details = details.get(key) if isinstance(details, dict) else None
                if isinstance(details, dict) and details.get("error"):
                    path = "$.prompt_filter_results[%d].content_filter_results.defender_for_ai.details.error" % index
                    warnings.append({"kind": "provider_filter_metadata", "provider": "defender_for_ai",
                                     **error_metadata(details["error"], secrets, path)})
        response = value.get("response") or value.get("message") or value
        if isinstance(response, dict) and isinstance(response.get("model"), str):
            models.add(response["model"])
        if backend == "responses" and kind in ("response.completed", "response.failed", "response.incomplete", "response.cancelled"):
            terminal = kind.split(".", 1)[1]
            if not isinstance(value.get("response"), dict) or value["response"].get("status") != terminal:
                malformed = True
            terminals.append(terminal)
        if backend == "messages" and kind == "message_delta":
            reason = value.get("delta", {}).get("stop_reason")
            if reason:
                finish = reason in ("end_turn", "tool_use", "stop_sequence")
                if not finish:
                    terminals.append("incomplete")
        if backend == "messages" and kind == "message_stop":
            done = True
        for choice in value.get("choices", []) if backend == "chat_completions" and isinstance(value.get("choices", []), list) else []:
            if isinstance(choice, dict) and choice.get("finish_reason"):
                finish = choice["finish_reason"] in ("stop", "tool_calls", "function_call")
                if not finish:
                    terminals.append("incomplete")
                if "message" in choice:
                    done = True
    if rejection:
        category = "post_limit" if rejection == "post_limit" else "invalid_route"
    elif status in (401, 403):
        category = "auth"
    elif status == 429:
        category = "rate_limit"
    elif status == 404:
        category = "unavailable"
    elif status == 408:
        category = "timeout"
    elif status >= 500:
        category = "transport"
    elif not 200 <= status < 300:
        category = "api_error"
    elif errors or "failed" in terminals:
        category = "sse_error"
    elif malformed:
        category = "protocol_error"
    elif "cancelled" in terminals:
        category = "cancelled"
    elif "incomplete" in terminals:
        category = "partial"
    elif backend == "responses" and terminals and terminals[-1] == "completed":
        category = "completed"
    elif backend != "responses" and finish and done:
        category = "completed"
    else:
        category = "partial"
    if category not in ("completed", "partial", "cancelled") and not errors:
        errors = [error_metadata({}, secrets, "$")]
    return {"status": category, "http_status": status, "errors": errors, "warnings": warnings,
            "terminal": terminals[-1] if terminals else ("done" if done else "missing"),
            "malformed": malformed, "capture_rejection": rejection,
            "response_encoding": str(headers["content-encoding"]).strip().lower() if "content-encoding" in headers else None,
            "returned_models": [{"model": m if m in known_models else None, "sha256": digest(m)}
                                for m in sorted(models)],
            "retry_after": headers.get("retry-after") if str(headers.get("retry-after", "")).isdigit() else None}


def is_catalog_probe(request):
    return (request.get("method") == "GET" and request.get("path") == "/"
            and request.get("body") in (None, "")
            and not any(k.lower() == "x-grok-req-id" and str(v).strip()
                        for k, v in request.get("headers", {}).items()))


def request_assignment(body, headers, phase):
    marker = headers.get("x-grok-req-id")
    marked = isinstance(marker, str) and bool(marker.strip())
    tools = body.get("tools", [])
    names = []
    for tool in tools if isinstance(tools, list) else []:
        if isinstance(tool, dict):
            function = tool.get("function") if isinstance(tool.get("function"), dict) else tool
            names.append(function.get("name"))
    choice = body.get("tool_choice")
    forced = choice in ("required", "any") if isinstance(choice, str) else False
    if isinstance(choice, dict):
        selected = choice.get("function") if isinstance(choice.get("function"), dict) else choice
        forced = choice.get("type") in ("any", "required") or selected.get("name") == "session_title"
    if names == ["session_title"] and forced and not marked:
        return "auxiliary", "session_title_tools_choice_and_empty_id", marked
    if phase == "switch":
        return "auxiliary", "explicit_set_model_interval", marked
    if marked and phase in ("native", "diagnostic", "source", "destination") and names != ["session_title"]:
        return "main", "marked_request_in_user_turn", marked
    return "unassigned", "insufficient_assignment_evidence", marked


def inspect_request(path, profile, phase, turn, cap, known_models, secrets):
    request = read_json(path)
    n = request.get("n")
    if type(n) is not int or n < 1 or n != int(path.stem.split("-")[1]):
        raise MatrixError("invalid_request_identity")
    body = request.get("body")
    origin = next((o["origin"] for o in cap.manifest["origins"] if o["directory"] == path.parent.name), None)
    routes = [r for r in cap.routes if r["origin"] == origin and r["path"] == request.get("path")
              and isinstance(body, dict) and r["model"] == body.get("model")]
    response_path = path.with_name("resp-%03d.jsonl" % n)
    metadata = {"status": "partial", "http_status": None, "errors": [], "terminal": "missing"}
    if response_path.exists():
        try:
            records = [json.loads(line) for line in response_path.read_text().splitlines()]
        except ValueError as exc:
            raise MatrixError("malformed_capture_jsonl") from exc
        if not records or records[0].get("n") != n:
            raise MatrixError("request_response_identity_mismatch")
        backend = routes[0]["api_backend"] if len(routes) == 1 else profile["api_backend"]
        metadata = response_metadata(records, backend, known_models, secrets)
    invalid_path = path.with_name("resp-%03d.invalid.json" % n)
    if invalid_path.exists():
        marker = read_json(invalid_path)
        codes = {"unexpected_content_encoding", "content_length_mismatch", "incomplete_transfer", "invalid_content_length"}
        metadata.update(status="invalid_evidence", capture_invalid={
            "code": marker.get("code") if marker.get("code") in codes else "unknown",
            **{k: v for k, v in marker.items() if k in ("upstream_status", "expected_bytes", "observed_bytes") and type(v) is int}})
    catalog_probe = is_catalog_probe(request) and metadata.get("capture_rejection") == "policy"
    body = request.get("body")
    if not isinstance(body, dict):
        if not catalog_probe:
            raise MatrixError("nonobject_request_body")
        body = {}
    headers = {k.lower(): v for k, v in request.get("headers", {}).items()}
    marker = headers.get("x-grok-req-id")
    assignment, assignment_basis, marked = request_assignment(body, headers, phase)
    if catalog_probe:
        assignment, assignment_basis = "instrument", "locally_refused_catalog_get"
    main = assignment == "main"
    if catalog_probe and origin is not None:
        metadata["status"] = "catalog_probe_blocked"
    elif len(routes) != 1 or (main and (body.get("model") != profile["wire_model_id"] or
                                      routes[0]["api_backend"] != profile["api_backend"] or
                                      routes[0]["origin"] + routes[0]["base_path"] != profile["base_url"].rstrip("/"))):
        metadata["status"] = "invalid_route"
    request_encoding = headers.get("accept-encoding")
    if (invalid_path.exists() or metadata.get("response_encoding") not in (None, "identity")
            or (request.get("method") == "POST" and not metadata.get("capture_rejection") and request_encoding != "identity")):
        metadata["status"] = "invalid_evidence"
    artifact = {"request": str(path.relative_to(cap.capture_dir)), "request_sha256": file_hash(path)}
    if invalid_path.exists():
        artifact.update(invalid=str(invalid_path.relative_to(cap.capture_dir)), invalid_sha256=file_hash(invalid_path))
    request_raw = path.with_suffix(".raw")
    if request_raw.exists():
        artifact.update(request_raw=str(request_raw.relative_to(cap.capture_dir)), request_raw_sha256=file_hash(request_raw))
    if response_path.exists():
        artifact.update(response=str(response_path.relative_to(cap.capture_dir)), response_sha256=file_hash(response_path))
    raw = response_path.with_suffix(".raw")
    if raw.exists():
        artifact.update(raw=str(raw.relative_to(cap.capture_dir)), raw_sha256=file_hash(raw))
    return {**metadata, "capture_id": cap.manifest["run_id"] + ":" + str(n), "n": n,
            "method": request["method"] if request.get("method") in ("GET", "POST") else "unknown",
            "phase": phase if main else ("auxiliary" if assignment != "unassigned" else "unassigned"),
            "observed_window": phase, "turn": turn, "assignment": assignment, "assignment_basis": assignment_basis,
            "request_encoding": request_encoding if request_encoding in (None, "identity") else "unexpected",
            "main": main, "marked": marked, "request_id_sha256": digest(marker) if marked else None,
            "profile_id": profile["profile_id"] if main else None,
            "requested_model": body.get("model") if body.get("model") in known_models else None,
            "requested_model_sha256": digest(body.get("model")), "wire": routes[0]["api_backend"] if routes else None,
            "origin": origin, "path": routes[0]["path"] if routes else ("/" if catalog_probe else None), "artifacts": artifact}


def abort_requests(requests):
    return any(r["status"] in RIG_STATUSES or r.get("assignment") == "unassigned"
               or (r.get("main") and r["status"] != "completed") for r in requests)


def case_verdict(case, requests, turns, failure=None, snapshots=()):
    bad = [request for request in requests if request["status"] not in ("completed", "catalog_probe_blocked")]
    rig = next((request for request in bad if request["status"] in RIG_STATUSES), None)
    culprit = rig or next((r for r in bad if r.get("main")), None) or (bad[0] if bad else None)
    status = (failure if failure in RIG_STATUSES else None) or (culprit["status"] if culprit else failure) or "completed"
    if failure in ("cancelled", "timeout") and status in ("completed", "partial"):
        status = failure
    phase = culprit["phase"] if culprit else (turns[-1]["phase"] if turns else "startup")
    candidates = [r for r in bad if r["status"] in ("api_error", "sse_error", "protocol_error", "partial")
                  and (r["status"] == "api_error" or r["phase"] == "destination")]
    clusters = sorted({digest([case["source"], case["target"], r.get("origin"), r.get("requested_model"),
                               r.get("wire"), r.get("path"), r.get("phase"), r.get("observed_window"),
                               r["http_status"], r.get("errors", [])]) for r in candidates})
    ambiguous = any(r.get("assignment") == "unassigned" for r in requests)
    if ambiguous:
        status = "invalid_evidence"
    if status in RIG_STATUSES:
        clusters = []
    stages = {s["stage"] for s in snapshots}
    evidence_valid = status not in RIG_STATUSES and not ambiguous
    def usable(phase_name, indices, required_stages):
        actual = [t for t in turns if t["phase"] == phase_name]
        return (evidence_valid and {t.get("turn") for t in actual} == set(indices)
                and all(t.get("acp_ok") and t["stop"] == "end_turn" for t in actual)
                and required_stages <= stages and all(
                    any(r.get("main") and r["turn"] == i for r in requests) and
                    all(r["status"] == "completed" for r in requests if r.get("main") and r["turn"] == i)
                    for i in indices))
    source_phase = "source" if case["kind"] in PAIR_KINDS else case["kind"]
    source_ok = usable(source_phase, (1, 2), {"after_" + source_phase + "_1", "after_" + source_phase + "_2"})
    target_ok = usable("destination", (3, 4), {"after_target_1", "after_target_2"}) if case["kind"] in PAIR_KINDS else source_ok
    history_ok = source_ok and target_ok and (case["kind"] not in PAIR_KINDS or {"before_switch", "after_switch"} <= stages)
    return {"status": status, "termination": failure, "failure_phase": phase if status != "completed" else None,
            "history_eligible": history_ok, "source_history_eligible": source_ok, "target_history_eligible": target_ok,
            "evidence_valid": evidence_valid, "snapshots": list(snapshots),
            "cohort": ("gateway_profile_variant" if case["kind"] == "gateway_pair" else (
                "diagnostic" if case["kind"] == "diagnostic" else (
                "self_control" if case["kind"] == "pair" and case["source"] == case["target"] else (
                    "crosswire" if phase == "destination" and case["kind"] == "pair" else "native_or_source")))),
            "repeat_candidate": bool(clusters) and status not in RIG_STATUSES | TRANSIENT,
            "clusters": clusters, "posts": sum(not r.get("capture_rejection") for r in requests),
            "captured_requests": len(requests), "requests": requests, "turns": turns}


def toml_value(value):
    if isinstance(value, dict):
        return "{" + ", ".join(json.dumps(k) + " = " + toml_value(v) for k, v in value.items() if v is not None) + "}"
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(v) for v in value) + "]"
    return json.dumps(value)


def freeze_history(root, home, sid, stage, after_n, through_n, runner, secrets=()):
    root = Path(root).resolve()
    try:
        uuid.UUID(sid)
    except (ValueError, TypeError, AttributeError) as exc:
        raise MatrixError("invalid_owned_session_id", "session_directory") from exc
    owned = Path(home.home).resolve()
    if not owned.is_relative_to(root) or not Path(home.cwd).resolve().is_relative_to(root):
        raise MatrixError("session_outside_owned_case", "session_directory")
    session = owned / "sessions" / runner.encode_cwd_dirname(home.cwd) / sid
    required = ("chat_history.jsonl", "summary.json")
    names = required + ("prompt_context.json", "usage.json", "signals.json")
    secret_bytes = {value.encode() for secret in secrets if secret for value in (secret, json.dumps(secret)[1:-1])}
    stamp = lambda info: (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns)
    for attempt in range(1, 4):
        buffers, versions, omitted = {}, {}, []
        required_error, retry_error = None, None
        for name in names:
            source = session / name
            if session.is_symlink() or not session.resolve().is_relative_to(owned):
                raise MatrixError("session_outside_owned_case", name)
            if source.is_symlink() or not source.resolve().is_relative_to(session.resolve()):
                raise MatrixError("session_store_symlink", name)
            error = None
            try:
                before = source.stat()
                data = source.read_bytes()
                if source.is_symlink() or not source.resolve().is_relative_to(owned):
                    raise MatrixError("session_store_symlink", name)
                after = source.stat()
                if any(secret in data for secret in secret_bytes):
                    raise MatrixError("secret_in_owned_history", name)
                if stamp(before) != stamp(after) or len(data) != after.st_size:
                    error = MatrixError("history_changed_during_snapshot", name)
                else:
                    text = data.decode("utf-8")
                    values = [json.loads(line) for line in text.splitlines() if line.strip()] if name.endswith(".jsonl") else [json.loads(text)]
                    if not values or not all(isinstance(value, dict) for value in values):
                        raise ValueError
                    buffers[name], versions[name] = data, stamp(after)
            except FileNotFoundError:
                error = MatrixError("missing_owned_history_store", name)
            except OSError:
                error = MatrixError("unreadable_owned_history_store", name)
            except (ValueError, UnicodeError):
                error = MatrixError("unparseable_owned_history_store", name)
            if error is not None:
                if name in required:
                    required_error = error
                    break
                omitted.append({"file_category": name, "code": error.code, "attempts": attempt})
                if error.code != "missing_owned_history_store":
                    retry_error = error
        # Required bytes must stay stable across the entire metadata read window.
        if required_error is None:
            for name in required:
                source = session / name
                if session.is_symlink() or not session.resolve().is_relative_to(owned):
                    raise MatrixError("session_outside_owned_case", name)
                if source.is_symlink() or not source.resolve().is_relative_to(session.resolve()):
                    raise MatrixError("session_store_symlink", name)
                try:
                    before = source.stat()
                    data = source.read_bytes()
                    if source.is_symlink() or not source.resolve().is_relative_to(owned):
                        raise MatrixError("session_store_symlink", name)
                    after = source.stat()
                    if any(secret in data for secret in secret_bytes):
                        raise MatrixError("secret_in_owned_history", name)
                    if stamp(before) != versions[name] or stamp(after) != versions[name] or data != buffers[name]:
                        required_error = MatrixError("history_changed_during_snapshot", name)
                except FileNotFoundError:
                    required_error = MatrixError("missing_owned_history_store", name)
                except OSError:
                    required_error = MatrixError("unreadable_owned_history_store", name)
                if required_error is not None:
                    break
        if required_error is not None and attempt == 3:
            raise required_error
        if attempt < 3 and (required_error is not None or retry_error is not None):
            time.sleep(0.01)
            continue
        break
    destination = root / "snapshots" / stage
    if destination.exists() or destination.is_symlink():
        raise MatrixError("snapshot_stage_exists", "snapshot_directory")
    temporary = destination.with_name("." + destination.name + "." + uuid.uuid4().hex + ".tmp")
    temporary.mkdir(mode=0o700, parents=True, exist_ok=False)
    receipt = {"stage": stage, "session_id_sha256": digest(sid), "read_attempts": attempt,
               "request_interval": {"after_n": after_n, "through_n": through_n}, "files": [],
               "absent_metadata": [item["file_category"] for item in omitted if item["code"] == "missing_owned_history_store"],
               "omitted_metadata": omitted}
    for name, data in buffers.items():
        target = temporary / name
        try:
            fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, "wb") as stream:
                stream.write(data)
                stream.flush()
                os.fsync(stream.fileno())
            receipt["files"].append({"path": str((destination / name).relative_to(root)), "sha256": file_hash(target), "bytes": len(data)})
        except OSError as exc:
            raise MatrixError("snapshot_write_failed", name) from exc
    atomic_json(temporary / "receipt.json", {**receipt, "session_id": sid})
    os.rename(temporary, destination)
    directory = os.open(destination.parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)
    return receipt


def make_home(root, plan, case):
    home = types.SimpleNamespace(home=str(root / "home"), cwd=str(root / "cwd"))
    for directory in (Path(home.home), Path(home.cwd), root / "tmp", Path(home.home) / "hooks"):
        directory.mkdir(mode=0o700, parents=True, exist_ok=False)
    all_profiles = {p["profile_id"]: p for p in plan["catalog"]["profiles"]}
    profiles = [copy.deepcopy(all_profiles[pid]) for pid in dict.fromkeys((case["source"], case["target"]))]
    if case["kind"] == "diagnostic":
        profiles[0]["api_backend"] = case["wire"]
    if case["kind"] == "gateway_pair":
        for profile in profiles:
            variant = plan["gateway_variants"].get(profile["profile_id"])
            if variant and case.get("profile_variants", {}).get(profile["profile_id"]) == variant["variant_id"]:
                profile["api_backend"] = variant["api_backend"]
    if any(p["api_backend"] not in BACKENDS for p in profiles):
        raise MatrixError("native_wire_unknown")
    ceiling = plan["limits"]["output_tokens"]
    for profile in profiles:
        advertised = profile.get("token_window", {}).get("max_output_tokens")
        configured = plan["model_rows"][profile["profile_id"]].get("max_completion_tokens")
        for limit in (advertised, configured):
            if type(limit) is int and limit > 0:
                ceiling = min(ceiling, limit)
    wire_counts = collections.Counter(p["wire_model_id"] for p in profiles)
    keys = {p["profile_id"]: (p["wire_model_id"] if wire_counts[p["wire_model_id"]] == 1 else
                               "matrix-" + digest(p["profile_id"])[:16]) for p in profiles}
    config = {"models": {"default": keys[case["source"]], "allowed_models": list(keys.values())},
              "cli": {"use_leader": False},
              "features": {"turn_summary": False, "managed_config": False, "backend_tools": False},
              "compat.claude": {"hooks": False, "mcps": False},
              "compat.cursor": {"hooks": False, "mcps": False},
              "marketplace": {"default_skills_installs_purged": True},
              "endpoints": {"models_base_url": "http://127.0.0.1:1", "default_env_key": profiles[0]["credential_env"],
                            "default_api_backend": profiles[0]["api_backend"]}}
    for profile in profiles:
        row = copy.deepcopy(plan["model_rows"][profile["profile_id"]])
        headers = row.get("extra_headers") or {}
        if not isinstance(headers, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in headers.items()):
            raise MatrixError("invalid_protocol_headers")
        row["extra_headers"] = {k: v for k, v in headers.items() if k.lower() != "accept-encoding"}
        row["extra_headers"].update(plan["transport"]["request_headers"])
        row.update(model=profile["wire_model_id"], base_url=profile["base_url"], env_key=profile["credential_env"],
                   api_backend=profile["api_backend"], max_completion_tokens=ceiling)
        config["model." + json.dumps(keys[profile["profile_id"]])] = row
    text = "".join("[" + section + "]\n" + "".join(k + " = " + toml_value(v) + "\n"
                    for k, v in values.items() if v is not None) for section, values in config.items())
    (Path(home.home) / "config.toml").write_text(text)
    deny = root / "deny.py"
    deny.write_text(DENY_SCRIPT)
    atomic_json(Path(home.home) / "hooks" / "deny-all.json", {"hooks": {"PreToolUse": [
        {"matcher": ".*", "hooks": [{"type": "command", "command": shlex.join([sys.executable, str(deny)]), "timeout": 5}]}]}})
    atomic_json(root / "identities.json", [{"profile_id": p["profile_id"], "config_key": keys[p["profile_id"]],
                "wire_model_id": p["wire_model_id"], "wire": p["api_backend"],
                "model_family": plan["model_rows"][p["profile_id"]].get("model_family"),
                "output_ceiling": ceiling, "transport_profile": plan["transport"]["name"],
                "native_wire": all_profiles[p["profile_id"]]["api_backend"],
                "variant": case.get("profile_variants", {}).get(p["profile_id"], case.get("variant", "native"))} for p in profiles])
    return home, profiles, keys, ceiling


class SecretLog:
    def __init__(self, stream, secrets):
        self.stream, self.secrets, self.pending, self.closed = stream, secrets, "", False

    def write(self, text):
        self.pending += text
        while "\n" in self.pending:
            line, self.pending = self.pending.split("\n", 1)
            self.stream.write(redact(line, self.secrets) + "\n")
        if len(self.pending) > 8 * 1024 * 1024:
            raise MatrixError("acp_output_limit")

    def flush(self):
        self.stream.flush()

    def close(self):
        if not self.closed:
            self.stream.write(redact(self.pending, self.secrets))
            self.stream.close()
            self.closed = True


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def execute_case(plan, case, root, max_posts):
    secrets = [os.environ.get(p["credential_env"], "") for p in plan["catalog"]["profiles"]]
    output = SecretLog((Path(root) / "runner.log").open("w"), secrets)
    try:
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            return _execute_case(plan, case, root, max_posts)
    finally:
        output.close()


def _execute_case(plan, case, root, max_posts):
    """One fresh owned session; called in a spawned worker, never a thread."""
    root = Path(root)
    requests, turns, private_events, observed, snapshots = [], [], [], set(), []
    snapshot_n = 0
    snapshot_stage, rig_error = None, None
    session, cap, failure, switch, sid = None, None, None, None, None
    catalog_socket = None
    started = time.monotonic()
    profiles, secrets = [], []
    active_phase, active_turn, active_profile = "unassigned", 0, None
    old_term, old_alarm = signal.getsignal(signal.SIGTERM), signal.getsignal(signal.SIGALRM)
    def cancel(signum, frame):
        raise CaseCancelled()
    def timeout(signum, frame):
        raise TimeoutError()
    signal.signal(signal.SIGTERM, cancel)
    signal.signal(signal.SIGALRM, timeout)
    signal.setitimer(signal.ITIMER_REAL, plan["limits"]["case_seconds"])
    try:
        verify_plan(plan)
        if case["kind"] == "gateway_pair":
            source = read_json(root / "source.json")
            for pid, variant_id in case["profile_variants"].items():
                basis = source.get("control_basis", {}).get(pid, {})
                aid = basis.get("attempt_id", "")
                if (basis.get("variant_id") != variant_id or not basis.get("history_eligible")
                        or not re.fullmatch(r"diagnostic-[0-9a-f]{24}-a[0-9]+", aid)):
                    raise MatrixError("unqualified_gateway_variant")
                control_path = root.parent / aid / "result.json"
                if file_hash(control_path) != basis.get("result_sha256"):
                    raise MatrixError("gateway_control_checksum_mismatch")
                control = read_json(control_path)
                if (not control.get("history_eligible") or control.get("plan_hash") != plan["plan_hash"]
                        or control.get("case_id") != plan["gateway_variants"][pid]["control_case_id"]):
                    raise MatrixError("unqualified_gateway_variant")
        runner = load_module("_catalog_matrix_run", plan["pins"]["runner"]["path"])
        capture_module = load_module("_catalog_matrix_capture", plan["pins"]["capture"]["path"])
        home, profiles, keys, ceiling = make_home(root, plan, case)
        active_profile = profiles[0]
        credentials = {p["credential_env"]: os.environ.get(p["credential_env"], "") for p in plan["catalog"]["profiles"]}
        secrets = [value for value in credentials.values() if value]
        if any(not credentials[p["credential_env"]].strip() for p in profiles):
            return {"status": "auth", "reason": "missing_named_credential", "posts": 0, "requests": [], "repeat_candidate": False}
        known_models = {p["wire_model_id"] for p in plan["catalog"]["profiles"]}
        cap = capture_module.ProviderCapture(home, list(keys.values()), credentials, root / "capture",
                                             max_posts=max_posts, max_output_tokens=ceiling)
        cap.__enter__()
        import socket
        catalog_socket = socket.socket()
        catalog_socket.bind(("127.0.0.1", 0))
        # Keep catalog discovery off inference routes; this owned port never listens.
        config_path = Path(home.home) / "config.toml"
        config_path.write_text(config_path.read_text().replace('models_base_url = "http://127.0.0.1:1"',
                              'models_base_url = ' + json.dumps("http://127.0.0.1:%d/v1" % catalog_socket.getsockname()[1])))
        allowed = {"PATH", "LANG", "LC_ALL", "TZ", "TERM", "GROK_AUTH_EXPIRED"} | {p["credential_env"] for p in profiles}
        env = {k: v for k, v in cap.client_env().items() if k in allowed}
        env.update(HOME=home.home, GROK_HOME=home.home, XDG_CONFIG_HOME=home.home + "/xdg-config",
                   XDG_CACHE_HOME=home.home + "/xdg-cache", TMPDIR=str(root / "tmp"), PYTHONDONTWRITEBYTECODE="1")
        session = runner.AcpSession(plan["pins"]["binary"]["path"], home.home, home.cwd, keys[case["source"]],
                                    str(root / "acp.log"), timeout_s=plan["limits"]["turn_seconds"],
                                    init_timeout_s=min(60, plan["limits"]["turn_seconds"]),
                                    set_model_timeout_s=min(60, plan["limits"]["turn_seconds"]), env=env)
        session.log = SecretLog(session.log, secrets)
        session.start()
        sid = session.session_id
        atomic_json(root / "owned-processes.json", {"worker": os.getpid(), "acp": session.proc.pid, "capture": cap.proc.pid})
        def collect(profile, phase, number):
            nonlocal failure
            try:
                cap.wait_idle(timeout=min(5, plan["limits"]["turn_seconds"]))
            except capture_module.CaptureError:
                failure = "invalid_evidence"
            batch = []
            for path in cap.request_paths():
                n = int(path.stem.split("-")[1])
                if n in observed:
                    continue
                observed.add(n)
                batch.append(inspect_request(path, profile, phase, number, cap, known_models, secrets))
            requests.extend(batch)
            return batch
        def snapshot(stage):
            nonlocal snapshot_n, snapshot_stage
            snapshot_stage = stage
            end = max(observed, default=0)
            try:
                snapshots.append(freeze_history(root, home, sid, stage, snapshot_n, end, runner, secrets))
            except OSError as exc:
                raise MatrixError("snapshot_io_failed", "snapshot_directory") from exc
            snapshot_n = end
            snapshot_stage = None
        collect(profiles[0], "unassigned", 0)
        count = 4 if case["kind"] in PAIR_KINDS else 2
        for index in range(count):
            if failure or abort_requests(requests):
                break
            if index == 2:
                snapshot("before_switch")
                active_phase, active_turn, active_profile = "switch", 0, profiles[-1]
                response = session.set_model(keys[case["target"]])
                private_events.append({"switch": response})
                switch = {"acknowledged": "result" in response, "same_session": session.session_id == sid}
                collect(profiles[-1], "switch", 0)
                if not switch["acknowledged"] or not switch["same_session"]:
                    failure = "acp_error" if switch["same_session"] else "invalid_evidence"
                    break
                snapshot("after_switch")
                if failure or abort_requests(requests):
                    break
            profile = profiles[-1] if index >= 2 else profiles[0]
            phase = ("source" if index < 2 else "destination") if case["kind"] in PAIR_KINDS else case["kind"]
            active_phase, active_turn, active_profile = phase, index + 1, profile
            before = time.monotonic()
            response, stop = session.prompt(plan["prompts"][index], timeout=plan["limits"]["turn_seconds"])
            private_events.append({"phase": phase, "turn": index + 1, "response": response, "stop": stop})
            batch = collect(profile, phase, index + 1)
            turns.append({"phase": phase, "turn": index + 1, "seconds": round(time.monotonic() - before, 3),
                          "stop": stop if stop in ("end_turn", "error", "cancelled", "max_tokens") else "unknown",
                          "main_requests": sum(r["main"] for r in batch), "captured_requests": len(batch),
                          "acp_ok": "error" not in response and stop == "end_turn"})
            if "error" not in response and stop == "end_turn":
                stage = "after_target_%d" % (index - 1) if index >= 2 else "after_%s_%d" % (phase, index + 1)
                snapshot(stage)
            if not any(r["main"] for r in batch):
                failure = "invalid_evidence"
            elif "error" in response or stop != "end_turn":
                failure = "timeout" if stop is None else ("cancelled" if stop == "cancelled" else "acp_error")
            if failure or abort_requests(requests):
                break
        collect(profiles[-1], "unassigned", 0)
        if sum(not r.get("capture_rejection") for r in requests) > max_posts:
            failure = "invalid_evidence"
    except CaseCancelled:
        failure = "cancelled"
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    except TimeoutError:
        failure = "timeout"
    except MatrixError as exc:
        failure = "secret_failure" if exc.code == "secret_in_owned_history" else "invalid_evidence"
        rig_error = {"code": exc.code, "file_category": exc.file_category, "stage": snapshot_stage}
        private_events.append({"rig_code": exc.code, "file_category": exc.file_category, "stage": snapshot_stage})
    except Exception as exc:
        failure = "rig_error"
        private_events.append({"exception_type": type(exc).__name__})
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        if session is not None:
            session.kill()
            if session.proc is not None:
                session.proc.wait(timeout=5)
                for pipe in (session.proc.stdin, session.proc.stdout):
                    if pipe is not None:
                        pipe.close()
            private_events.append({"session_updates": session.updates})
        if cap is not None:
            cap.stop()
            try:
                paths = cap.request_paths()
                numbers = [int(path.stem.split("-")[1]) for path in paths]
                if len(numbers) != len(set(numbers)):
                    raise MatrixError("duplicate_capture_identity")
                for path, number in zip(paths, numbers):
                    if number not in observed:
                        requests.append(inspect_request(path, active_profile, active_phase, active_turn,
                                                        cap, known_models, secrets))
                        observed.add(number)
            except Exception:
                failure = "invalid_evidence"
        if catalog_socket is not None:
            catalog_socket.close()
        atomic_json(root / "acp-events.json", json.loads(redact(encoded(private_events).decode(), secrets)))
        signal.signal(signal.SIGTERM, old_term)
        signal.signal(signal.SIGALRM, old_alarm)
    result = case_verdict(case, requests, turns, failure, snapshots)
    result.update(seconds=round(time.monotonic() - started, 3), switch=switch, rig_error=rig_error,
                  catalog_lookup="owned_bound_nonlistening_loopback", session_id_sha256=digest(sid) if sid else None,
                  capture_root=str(cap.capture_dir.relative_to(root)) if cap else None)
    if redact(encoded(result).decode(), secrets) != encoded(result).decode():
        return {"status": "secret_failure", "posts": None, "requests": [], "repeat_candidate": False}
    return result


def case_worker(plan, case, path, posts):
    os.umask(0o077)
    try:
        result = execute_case(plan, case, path, posts)
    except BaseException:
        result = {"status": "rig_error", "reason": "worker_failed", "posts": None, "requests": []}
    atomic_json(Path(path) / "worker-result.json", result)


def stop_worker(process, path):
    if not process.is_alive():
        process.join()
        return
    process.terminate()
    process.join(10)
    if process.is_alive():
        import subprocess
        owned = read_json(path / "owned-processes.json") if (path / "owned-processes.json").exists() else {}
        for kind in ("acp", "capture"):
            pid = owned.get(kind)
            if type(pid) is not int:
                continue
            parent = subprocess.run(["ps", "-p", str(pid), "-o", "ppid="], capture_output=True, timeout=2)
            if parent.stdout.strip() == str(process.pid).encode():
                with contextlib.suppress(ProcessLookupError):
                    if kind == "acp" and os.getpgid(pid) == pid:
                        os.killpg(pid, signal.SIGKILL)
                    else:
                        os.kill(pid, signal.SIGKILL)
        process.kill()
        process.join(5)


def update_backoff(ledger, case, result):
    if result.get("status") in RIG_STATUSES:
        return
    profiles = {p["profile_id"]: p for p in ledger.plan["catalog"]["profiles"]}
    selected = [profiles[pid] for pid in dict.fromkeys((case["source"], case["target"]))]
    for provider in dict.fromkeys(p["provider"] for p in selected):
        pids = {p["profile_id"] for p in selected if p["provider"] == provider}
        origins = {"/".join(p["base_url"].split("/")[:3]) for p in selected if p["provider"] == provider}
        relevant = [r for r in result.get("requests", [])
                    if r.get("profile_id") in pids or r.get("origin") in origins]
        bad = [r for r in relevant if r.get("http_status") == 429 or (r.get("http_status") or 0) >= 500]
        previous = ledger.state["backoff"].get(provider, {"failures": 0, "until": 0})
        if bad:
            failures = previous["failures"] + 1
            delay = max([min(300, 5 * 2 ** min(failures, 6))] +
                        [int(r["retry_after"]) for r in bad if r.get("retry_after")])
            delay += int(case["case_id"][-4:], 16) / 65536
            if failures >= 3:
                delay = max(delay, 300)
            ledger.state["backoff"][provider] = {"failures": failures, "until": time.time() + delay,
                                                "circuit_open": failures >= 3}
        elif (any(r["status"] == "completed" for r in relevant)
              and all(r["status"] in ("completed", "catalog_probe_blocked") for r in relevant)
              and previous["until"] <= time.time()):
            ledger.state["backoff"][provider] = {"failures": 0, "until": 0, "circuit_open": False}


def repeat_allowed(ledger, cid, recovery=False):
    row = ledger.state["rows"][cid]
    if not row.get("baseline_attempt"):
        return False
    if recovery and row["baseline_status"] in ("interrupted", "cancelled", "timeout"):
        if row.get("baseline_quarantine_until", 0) > time.time():
            raise MatrixError("interrupted_worker_quarantine")
        return True
    return row.get("baseline_repeat_candidate", False)


def run_batch(ledger, *, selection, max_cases, max_posts, concurrency=2, run_seconds=None,
              repeat=False, repeat_errors=False, executor=None, free_bytes=None):
    plan = ledger.plan
    verify_plan(plan)
    if executor is None and "capture" not in plan["pins"]:
        raise MatrixError("provider_capture_not_pinned")
    if (type(max_cases) is not int or max_cases < 1 or type(max_posts) is not int or max_posts < 1
            or concurrency not in (1, 2, 3, 4) or not selection):
        raise MatrixError("explicit_selection_and_positive_budgets_required")
    seconds = plan["limits"]["run_seconds"] if run_seconds is None else run_seconds
    if not 0 < seconds <= plan["limits"]["run_seconds"]:
        raise MatrixError("invalid_run_seconds")
    rows, cases = ledger.state["rows"], ledger.cases
    if len(selection) != len(set(selection)) or any(cid not in cases for cid in selection):
        raise MatrixError("missing_or_duplicate_case_selection")
    ledger.recover()
    for row in rows.values():
        if row.get("latest_status") == "interrupted":
            prior = read_json(ledger.attempt_path(row["latest_result"]) / "result.json")
            if prior.get("quarantine_until", 0) > time.time():
                raise MatrixError("interrupted_worker_quarantine")
    if repeat:
        for cid in selection:
            if not repeat_allowed(ledger, cid, recovery=True):
                raise MatrixError("case_is_not_a_protocol_repeat_candidate")
    native_ids = [cid for cid, c in cases.items() if c["kind"] == "native"]
    control_ids = [cid for cid, c in cases.items() if c["kind"] in ("native", "diagnostic")]
    selected = set(selection)
    if any(cases[cid]["kind"] in PAIR_KINDS for cid in selection) and not any(cid in selected for cid in control_ids):
        if any(rows[cid]["status"] in ("planned", "running") for cid in control_ids):
            raise MatrixError("all_native_controls_must_finish_first")
    deadline = time.monotonic() + seconds
    jobs, attempted, reserved = {}, 0, 0
    batch = {"id": uuid.uuid4().hex, "status": "running", "selected_count": len(selection),
             "max_cases": max_cases, "max_posts": max_posts, "concurrency_requested": concurrency,
             "attempts_started": 0, "posts_reserved": 0, "started_at": time.time(), "storage": plan["storage"]}
    ledger.state["batch"] = batch
    ledger.save()
    context = multiprocessing.get_context("spawn")
    profiles = {p["profile_id"]: p for p in plan["catalog"]["profiles"]}
    failure, cancelled, low_disk = False, False, False
    free_bytes = free_bytes or (lambda: shutil.disk_usage(ledger.root).free)
    def storage_low(workers):
        free = free_bytes()
        if type(free) is not int or free < 0:
            raise MatrixError("invalid_free_space_observation")
        required = plan["storage"]["min_free_bytes"] + plan["storage"]["checkpoint_reserve"] + workers * plan["storage"]["active_worker_reserve"]
        batch.update(free_bytes=free, required_free_bytes=required)
        return free <= required
    def wants_repeat(cid):
        row = rows[cid]
        return ((repeat or repeat_errors) and row.get("counted_attempts", 0) < 3
                and repeat_allowed(ledger, cid, recovery=repeat))
    def controls_pending():
        return any(rows[cid]["status"] in ("planned", "running") or
                   (cid in selected and wants_repeat(cid)) for cid in control_ids)
    try:
        while True:
            for aid, job in list(jobs.items()):
                process, case, path, started_at = job
                if list(path.glob("capture/*/origin-*/resp-*.invalid.json")):
                    failure = True
                    batch.update(status="failed", reason="invalid_capture_transport")
                    ledger.save()
                    break
                for response in path.glob("capture/*/origin-*/resp-*.jsonl"):
                    with response.open() as stream:
                        first_line = stream.readline()
                    if first_line.endswith("\n"):
                        headers = json.loads(first_line).get("headers", {})
                        if any(k.lower() == "x-provider-capture-rejection" and v == "policy" for k, v in headers.items()):
                            request = read_json(response.with_name(response.name.replace("resp-", "req-")).with_suffix(".json"))
                            if is_catalog_probe(request):
                                continue
                            failure = True
                            batch.update(status="failed", reason="capture_policy_rejection")
                            ledger.save()
                            break
                if failure:
                    break
                if process is not None and process.is_alive() and time.monotonic() - started_at < plan["limits"]["case_seconds"] + 15:
                    continue
                if process is not None:
                    stop_worker(process, path)
                result_path = path / "worker-result.json"
                result = read_json(result_path) if result_path.exists() else {"status": "rig_error", "posts": None, "requests": []}
                ledger.finish(case, aid, result)
                update_backoff(ledger, case, result)
                failure |= result["status"] in RIG_STATUSES
                del jobs[aid]
                if failure:
                    break
            if failure or time.monotonic() >= deadline:
                break
            if storage_low(len(jobs)):
                low_disk = True
                batch.update(status="paused_low_disk", reason="low_disk")
                ledger.save()
                break
            ledger.mark_blocks(include_pairs=not controls_pending())
            native_pending = any(rows[cid]["status"] in ("planned", "running") for cid in native_ids)
            pending_controls = controls_pending()
            slots = min(concurrency, 2) if pending_controls else concurrency
            available = []
            for cid in selection:
                case, row = cases[cid], rows[cid]
                if row["status"] == "running" or any(job[1]["case_id"] == cid for job in jobs.values()):
                    continue
                repeat_case = wants_repeat(cid)
                if not repeat_case and (repeat or row["status"] != "planned"):
                    continue
                if (case["kind"] == "diagnostic" and native_pending) or (case["kind"] in PAIR_KINDS and pending_controls):
                    continue
                if any(not rows[control].get("history_eligible") for control in ledger.required_controls(case).values()):
                    continue
                providers = {profiles[pid]["provider"] for pid in (case["source"], case["target"])}
                if any(ledger.state["backoff"].get(p, {}).get("until", 0) > time.time() for p in providers):
                    continue
                available.append(case)
            while available and len(jobs) < slots and attempted < max_cases and reserved + plan["limits"]["case_posts"] <= max_posts:
                if storage_low(len(jobs) + 1):
                    low_disk = True
                    batch.update(status="paused_low_disk", reason="low_disk")
                    ledger.save()
                    break
                case = available.pop(0)
                posts = plan["limits"]["case_posts"]
                aid, path = ledger.start(case, posts)
                attempted += 1
                reserved += posts
                batch.update(attempts_started=attempted, posts_reserved=reserved)
                if executor is None:
                    process = context.Process(target=case_worker, args=(plan, case, str(path), posts))
                    process.start()
                else:
                    process = None
                jobs[aid] = (process, case, path, time.monotonic())
                ledger.save()
                if executor is not None:
                    atomic_json(path / "worker-result.json", executor(plan, case, path, posts))
            if low_disk:
                break
            exhausted = attempted >= max_cases or reserved + plan["limits"]["case_posts"] > max_posts
            if not jobs and (exhausted or not available):
                waiting = any(rows[cid]["status"] == "planned" for cid in selection)
                paused = any(b.get("until", 0) > time.time() for b in ledger.state["backoff"].values())
                if exhausted or not (waiting and paused):
                    break
            time.sleep(0.05 if jobs else 0.25)
    except (KeyboardInterrupt, CaseCancelled):
        cancelled = True
    except Exception:
        failure = True
    finally:
        for aid, (process, case, path, _) in list(jobs.items()):
            result_path = path / "worker-result.json"
            finished_before_stop = result_path.exists()
            invalid_before_stop = bool(list(path.glob("capture/*/origin-*/resp-*.invalid.json")))
            if process is not None:
                stop_worker(process, path)
            result = read_json(result_path) if result_path.exists() else {
                "status": "cancelled" if cancelled or failure else "timeout", "posts": None,
                "request_count_unknown": True, "requests": [], "history_eligible": False}
            if low_disk and not finished_before_stop and not invalid_before_stop:
                result.update(observed_status=result["status"], status="paused_low_disk", termination="low_disk",
                              retry_pending=True, history_eligible=False, repeat_candidate=False, clusters=[])
            elif list(path.glob("capture/*/origin-*/resp-*.invalid.json")):
                result.update(status="invalid_evidence", history_eligible=False, repeat_candidate=False, clusters=[])
                failure = True
            ledger.finish(case, aid, result)
        if not low_disk:
            ledger.mark_blocks(include_pairs=not controls_pending())
        try:
            verify_plan(plan)
        except Exception:
            failure = True
            batch["reason"] = "pin_integrity_failure"
        batch.update(status="failed" if failure else ("cancelled" if cancelled else ("paused_low_disk" if low_disk else "complete")),
                     finished_at=time.time(), deadline_reached=time.monotonic() >= deadline,
                     stop_reason="low_disk" if low_disk else ("deadline" if time.monotonic() >= deadline else (
                         "case_budget" if attempted >= max_cases else (
                             "post_budget" if reserved + plan["limits"]["case_posts"] > max_posts else "selection_exhausted"))))
        ledger.save()
    return ledger.summary()


class SafeParser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(2, '{"error":"invalid_cli_arguments"}\n')


def parser():
    root = SafeParser(description=__doc__)
    modes = root.add_subparsers(dest="mode", required=True)
    p = modes.add_parser("plan", help="Freeze the entire queue without inference")
    p.add_argument("--out", required=True)
    p.add_argument("--profiles", required=True)
    p.add_argument("--binary", required=True)
    p.add_argument("--binary-sha256", required=True)
    p.add_argument("--config-projection", required=True)
    p.add_argument("--min-free-gib", type=int, default=8)
    for key, default in LIMITS.items():
        p.add_argument("--" + key.replace("_", "-"), type=int, default=default)
    for mode in ("run", "repeat"):
        p = modes.add_parser(mode)
        p.add_argument("--out", required=True)
        p.add_argument("--live", action="store_true")
        select = p.add_mutually_exclusive_group(required=True)
        if mode == "run":
            select.add_argument("--select", choices=("all", "native", "pairs", "diagnostic", "gateway-pairs"))
        select.add_argument("--case-id", action="append")
        p.add_argument("--max-cases", type=int, required=True)
        p.add_argument("--max-posts", type=int, required=True)
        p.add_argument("--concurrency", type=int, choices=(1, 2, 3, 4), default=2)
        p.add_argument("--run-seconds", type=int)
        if mode == "run":
            p.add_argument("--repeat-errors", action="store_true", help="At most two fresh protocol-error repeats per case")
    for mode in ("summarize", "watch"):
        p = modes.add_parser(mode)
        p.add_argument("--out", required=True)
    return root


def main(argv=None):
    args = parser().parse_args(argv)
    os.umask(0o077)
    try:
        if args.mode == "plan":
            catalog = read_json(args.profiles)
            binary = Path(args.binary).expanduser().resolve()
            if not re.fullmatch(r"[0-9a-f]{64}", args.binary_sha256) or file_hash(binary) != args.binary_sha256:
                raise MatrixError("binary_pin_mismatch")
            projection_path = Path(args.config_projection)
            projection = read_json(projection_path)
            paths = {"driver": Path(__file__), "runner": HERE / "run.py", "config_projection": projection_path,
                     "wiretap": HERE.parent / "wiretap" / "wiretap.py", "profiles": Path(args.profiles),
                     "binary": binary, "python": Path(sys.executable)}
            capture = HERE / "provider_capture.py"
            if capture.is_file():
                paths["capture"] = capture
            pins = {k: {"path": str(p.resolve()), "sha256": file_hash(p)} for k, p in paths.items()}
            plan = build_plan(catalog, pins, projection, {k: getattr(args, k) for k in LIMITS}, args.min_free_gib * 1024 ** 3)
            root = private_root(args.out, create=True)
            atomic_json(root / "plan.json", plan)
            result = Ledger(root, plan).summary()
        else:
            root = private_root(args.out)
            plan = read_json(root / "plan.json")
            if args.mode in ("summarize", "watch"):
                while True:
                    state = read_json(root / "state.json")
                    if args.mode == "summarize":
                        result = summarize_state(plan, state)
                        break
                    status = state["batch"]["status"]
                    if status in ("complete", "failed", "cancelled", "paused_low_disk"):
                        print({"complete": "DONE", "failed": "FAILED", "cancelled": "CANCELLED", "paused_low_disk": "FAILED"}[status] + " " + status)
                        return 0
                    time.sleep(1)
            else:
                if not args.live:
                    raise MatrixError("live_flag_required")
                verify_plan(plan)
                with run_lock(root):
                    ledger = Ledger(root, plan)
                    if args.case_id:
                        selection = args.case_id
                    else:
                        kind = {"pairs": "pair", "gateway-pairs": "gateway_pair"}.get(args.select, args.select)
                        selection = [c["case_id"] for c in plan["cases"] if kind == "all" or c["kind"] == kind]
                    previous = signal.signal(signal.SIGTERM, lambda *_: (_ for _ in ()).throw(CaseCancelled()))
                    try:
                        result = run_batch(ledger, selection=selection, max_cases=args.max_cases, max_posts=args.max_posts,
                                           concurrency=args.concurrency, run_seconds=args.run_seconds, repeat=args.mode == "repeat",
                                           repeat_errors=getattr(args, "repeat_errors", False))
                    finally:
                        signal.signal(signal.SIGTERM, previous)
        print(json.dumps(result, sort_keys=True))
        return 1 if result.get("batch", {}).get("status") in ("failed", "cancelled", "paused_low_disk") else 0
    except MatrixError as exc:
        print("FAILED ledger" if args.mode == "watch" else json.dumps({"error": str(exc)}))
        return 2
    except Exception:
        print("FAILED ledger" if args.mode == "watch" else '{"error":"rig_error"}')
        return 2


def summarize_state(plan, state):
    pairs = [state["rows"][c["case_id"]] for c in plan["cases"] if c["kind"] == "pair"]
    pending = sum(r["status"] in ("planned", "running") for r in pairs)
    gateway = [state["rows"][c["case_id"]] for c in plan["cases"] if c["kind"] == "gateway_pair"]
    gateway_pending = sum(r["status"] in ("planned", "running") for r in gateway)
    all_pending = sum(r["status"] in ("planned", "running") for r in state["rows"].values())
    return {"plan_hash": plan["plan_hash"], "batch": state["batch"], "planned_count": len(pairs),
            "attempted_count": sum(bool(r["attempts"]) for r in pairs), "pending_count": pending,
            "original_matrix_terminal": pending == 0, "full_matrix_terminal": all_pending == 0,
            "gateway_planned_count": len(gateway), "gateway_attempted_count": sum(bool(r["attempts"]) for r in gateway),
            "gateway_pending_count": gateway_pending, "gateway_statuses": dict(collections.Counter(r["status"] for r in gateway)),
            "all_planned_count": len(state["rows"]), "all_pending_count": all_pending,
            "eligible_controls": sum(bool(state["rows"][c["case_id"]].get("history_eligible"))
                                     for c in plan["cases"] if c["kind"] in ("native", "diagnostic")),
            "pair_statuses": dict(collections.Counter(r["status"] for r in pairs)),
            "all_case_statuses": dict(collections.Counter(r["status"] for r in state["rows"].values())),
            "attempt_count": sum(len(r["attempts"]) for r in state["rows"].values()), "inventory": plan["counts"],
            "repeatable_case_count": sum(bool(r.get("repeatable_clusters")) for r in state["rows"].values()),
            "repeatable_cases": [cid for cid, r in state["rows"].items() if r.get("repeatable_clusters")][:20],
            "repeat_candidates": [cid for cid, r in state["rows"].items() if r.get("cluster_attempt_counts")][:20]}


if __name__ == "__main__":
    sys.exit(main())
