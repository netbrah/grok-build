#!/usr/bin/env python3
import argparse
from contextlib import redirect_stdout
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import signal
import ssl
import subprocess
import sys
import tempfile
import time
import urllib.request
import uuid
import tomllib

from capture import Capture
from common import (EXPECTED_VERSION, PROXY, Redactor, child_env, digest, outside_git,
                    private_write, read_json, safe_base, sanitized_config, scrub_tree,
                    sweep, toml_text, write_json)
from evidence import CHECKS, check_drive

SKILL = Path(__file__).resolve().parents[1]
REPO = SKILL.parents[2]
ROSTER = ("k5s6-smoke-sol", "k5s6-smoke-opus", "k5s6-smoke-qwen", "k5s6-smoke-grok",
          "k5s6-smoke-opus-searchon", "k5s6-native-opus-2turn-v2", "k5s6-native-sol-2turn",
          "ts-native-luna-2turn", "ts-native-terra61-2turn")


def emit(value):
    print(Redactor().scrub(json.dumps(value, ensure_ascii=False)).decode())


def state_for(run, require_home=True):
    run = Path(run).expanduser().resolve()
    state = read_json(run / "state.json")
    if state["evidence"] != str(run):
        raise ValueError("run directory differs from its ownership record")
    if require_home:
        root = Path(state["temp_root"])
        if root.is_symlink() or root == Path(state["operator_home"]) or not outside_git(root):
            raise ValueError("unsafe verification home")
        if (root / "owner.json").is_symlink() or read_json(root / "owner.json") != {"owner": state["owner"], "evidence": str(run)}:
            raise ValueError("verification home ownership marker missing or mismatched")
        if root in run.parents or root == run:
            raise ValueError("cleanup would remove the evidence")
    return state


def runner_root(explicit=None):
    selected = explicit or os.environ.get("VERIFY_GROK_REDTEAM_ROOT")
    candidates = [selected] if selected else [str(REPO.parent / "grok-build-responses/smoke/redteam"), str(REPO / "smoke/redteam")]
    for candidate in candidates:
        if (Path(candidate).expanduser() / "run.py").is_file():
            return str(Path(candidate).expanduser().resolve())
    raise ValueError("no redteam run.py at the selected root; supply --redteam-root")


def bind_capture(state, port):
    config = read_json(Path(state["evidence"]) / "seed.json")
    for name, row in config["model"].items():
        original = state["row_base_paths"][name]
        row["base_url"] = f"http://127.0.0.1:{port}" + original
    if not state["baked"]:
        config["endpoints"]["models_base_url"] = f"http://127.0.0.1:{port}/v1"
    private_write(Path(state["temp_root"]) / "grok-home/config.toml", toml_text(config))
    return config


def start_token(pid):
    result = subprocess.run(["ps", "-p", str(pid), "-o", "lstart="], capture_output=True, text=True, timeout=5)
    return result.stdout.strip() if result.returncode == 0 else None


def stop_group(process):
    if process is None:
        return
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        process.wait(timeout=3)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait(timeout=5)


def record_process(drive, process):
    write_json(Path(drive) / "process.json", {"pid": process.pid, "start_token": start_token(process.pid),
                                             "helper_pid": os.getpid(), "helper_start_token": start_token(os.getpid())})


def initialize(args):
    binary = Path(args.binary).expanduser().resolve(strict=True)
    source = Path(args.config).expanduser().resolve(strict=True)
    ca = Path(args.ca).expanduser().resolve(strict=True)
    ssl.create_default_context(cafile=str(ca))
    version = subprocess.check_output([str(binary), "--version"], text=True, timeout=15).strip()
    if version != args.expected_version:
        raise ValueError("installed binary version differs from the expected build")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", args.name):
        raise ValueError("run name must be a short filesystem label")
    evidence = Path(args.evidence_dir).expanduser().resolve() / args.name
    if not outside_git(evidence):
        raise ValueError("evidence must be outside Git, never inside the skill tree")
    if not outside_git(args.temp_parent):
        raise ValueError("temporary parent must be outside Git")
    selected_runner = runner_root(args.redteam_root)
    evidence.mkdir(parents=True, mode=0o700)
    args.created_run = True
    root = Path(tempfile.mkdtemp(prefix="verify-grok-", dir=args.temp_parent)).resolve()
    owner = str(uuid.uuid4())
    write_json(root / "owner.json", {"owner": owner, "evidence": str(evidence)})
    write_json(evidence / "state.json", {"owner": owner, "evidence": str(evidence), "temp_root": str(root),
                                        "operator_home": str(Path.home().resolve()), "source_config": str(source),
                                        "source_config_sha256": digest(source), "binary": str(binary), "binary_sha256": digest(binary),
                                        "cleaned": False, "initializing": True})
    for name in ("grok-home", "user-home", "work", "tmp"):
        (root / name).mkdir(mode=0o700)
    for name in ("sessions", "logs"):
        (evidence / name).mkdir(mode=0o700)
        (root / "grok-home" / name).symlink_to(evidence / name, target_is_directory=True)
    shutil.copyfile(ca, root / "grok-home/ca.pem")
    (root / "grok-home/ca.pem").chmod(0o600)
    baked = read_json(REPO / "crates/codegen/xai-grok-models/default_models.json") if args.baked else None
    config, routes = sanitized_config(tomllib.loads(source.read_text()), baked["models"] if baked else None)
    if args.without_code_execution:
        if args.baked:
            raise ValueError("negative config mutations cannot be combined with baked mode")
        config["model"][args.without_code_execution].pop("server_tools", None)
    if args.profile in ("compaction-local", "compaction-remote"):
        row = config["model"]["gpt-6.1-sol"]
        row["deferred_tools"] = "read_file"
        row["reasoning_effort"] = "low"
        if args.profile == "compaction-local":
            row["max_completion_tokens"] = 8192
        elif row.get("max_completion_tokens", 0) < 20000:
            raise ValueError("remote-v2 needs an existing output cap of at least 20000; refusing to widen it")
    if args.fixture != "none":
        fixture = SKILL / "fixtures" / ("fleet_mcp.py" if args.fixture == "fleet" else "refprobe_mcp.py")
        shutil.copyfile(fixture, root / "grok-home" / fixture.name)
        (root / "grok-home" / fixture.name).chmod(0o755)
        config["mcp_servers"] = {args.fixture: {"command": sys.executable, "args": [str(root / "grok-home" / fixture.name)]}}
    private_write(root / "grok-home/config.toml", toml_text(config))
    private_write(root / "grok-home/proxy-auth-stub.sh", "#!/bin/sh\nexit 1\n")
    (root / "grok-home/proxy-auth-stub.sh").chmod(0o755)
    write_json(evidence / "seed.json", config)
    private_write(evidence / "seed.toml", toml_text(config))
    if baked:
        write_json(evidence / "baked-expectations.json", {row["id"]: {"context_window": row["context_window"], "context_windows": row.get("context_windows", [])} for row in baked["models"]})
    state = {"owner": owner, "evidence": str(evidence), "temp_root": str(root), "operator_home": str(Path.home().resolve()),
             "source_config": str(source), "source_config_sha256": digest(source),
             "binary": str(binary), "binary_sha256": digest(binary), "version": version,
             "ca_sha256": digest(ca), "proxy": safe_base(args.proxy), "routes": routes,
             "row_base_paths": {name: urllib.parse.urlsplit(row["base_url"]).path for name, row in config["model"].items()},
             "cargo_home": str(Path(os.environ.get("CARGO_HOME", str(Path.home() / ".cargo"))).expanduser().resolve()),
             "rustup_home": str(Path(os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup"))).expanduser().resolve()),
             "redteam_root": selected_runner, "baked": args.baked, "fixture": args.fixture,
             "profile": args.profile, "cleaned": False,
             "helper_sha256": {name: digest(SKILL / "helpers" / name) for name in ("common.py", "capture.py", "evidence.py", "verify_grok.py")}}
    write_json(evidence / "state.json", state)
    emit({"status": "READY", "run": str(evidence), "temp_root": str(root), "binary_sha256": state["binary_sha256"]})
    return 0


def doctor(args):
    state = state_for(args.run)
    root = Path(state["temp_root"])
    env = child_env(state)
    version = subprocess.check_output([state["binary"], "--version"], env=env, text=True, timeout=15).strip()
    checks = {"binary_sha256_matches": digest(state["binary"]) == state["binary_sha256"],
              "version_matches": version == state["version"],
              "source_config_unchanged": digest(state["source_config"]) == state["source_config_sha256"],
              "temporary_HOME_not_operator_HOME": Path(env["HOME"]).resolve() != Path(state["operator_home"]),
              "temporary_GROK_HOME_not_operator_GROK_HOME": Path(env["GROK_HOME"]).resolve() != Path(state["operator_home"]) / ".grok",
              "home_outside_git": outside_git(root), "CA_matches": digest(root / "grok-home/ca.pem") == state["ca_sha256"],
              "CODEX_LLM_PROXY_KEY_present": bool(os.environ.get("CODEX_LLM_PROXY_KEY")),
              "Cargo_and_Rustup_homes_pinned": root not in Path(env["CARGO_HOME"]).parents and root not in Path(env["RUSTUP_HOME"]).parents}
    proxy_status = None
    if checks["CODEX_LLM_PROXY_KEY_present"]:
        key = os.environ["CODEX_LLM_PROXY_KEY"].split("key=", 1)[-1]
        request = urllib.request.Request(state["proxy"] + "/v1/models", headers={"Authorization": "Bearer " + key})
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=str(root / "grok-home/ca.pem"))))
        try:
            with opener.open(request, timeout=20) as response:
                proxy_status = response.status
                payload = json.loads(response.read(8_000_000))
                checks["proxy_reachable_and_authenticated"] = response.status == 200 and isinstance(payload.get("data"), list) and bool(payload["data"])
        except (OSError, ValueError) as failure:
            checks["proxy_reachable_and_authenticated"] = False
            proxy_status = getattr(failure, "code", None)
    else:
        checks["proxy_reachable_and_authenticated"] = False
    result = {"status": "PASS" if all(checks.values()) else "FAIL", "checks": checks,
              "binary": state["binary"], "binary_sha256": state["binary_sha256"], "version": version,
              "proxy_status": proxy_status, "HOME": env["HOME"], "GROK_HOME": env["GROK_HOME"],
              "CARGO_HOME": env["CARGO_HOME"], "RUSTUP_HOME": env["RUSTUP_HOME"]}
    write_json(Path(args.run) / "doctor.json", result)
    emit(result)
    return 0 if result["status"] == "PASS" else 1


def begin_drive(state, label):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", label):
        raise ValueError("drive label must be a short filesystem label")
    drive = Path(state["evidence"]) / "drives" / label
    drive.mkdir(parents=True, mode=0o700)
    state["latest_drive"] = label
    write_json(Path(state["evidence"]) / "state.json", state)
    return drive


def captured_command(state, drive, command, timeout, max_posts=12):
    process = None
    code = None
    timed_out = False
    with Capture(drive / "wire", state["routes"], state["proxy"], str(Path(state["temp_root"]) / "grok-home/ca.pem"), max_posts=max_posts, timeout=timeout) as capture:
        config = bind_capture(state, capture.port)
        private_write(drive / "effective-config.toml", toml_text(config))
        env = child_env(state)
        env["FLEET_CALL_LOG"] = str(drive / "mcp-calls.jsonl")
        write_json(drive / "command.json", {"argv": command, "cwd": str(Path(state["temp_root"]) / "work"), "environment_names": sorted(env)})
        with (drive / "stdout.txt").open("w") as output, (drive / "stderr.txt").open("w") as error:
            try:
                process = subprocess.Popen(command, cwd=Path(state["temp_root"]) / "work", env=env,
                                           stdout=output, stderr=error, start_new_session=True)
                record_process(drive, process)
                code = process.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
            finally:
                stop_group(process)
    scrub_tree(drive)
    return code, timed_out, (drive / "stdout.txt").read_text()


def headless(args):
    state = state_for(args.run)
    drive = begin_drive(state, args.label)
    command = [state["binary"], "-m", args.model, "-p", args.prompt, "--no-subagents", "--disable-web-search",
               "--max-turns", str(args.max_turns), "--always-approve"]
    if args.continue_session:
        command.append("-c")
    if args.effort:
        command.extend(["--reasoning-effort", args.effort])
    code, timed_out, text = captured_command(state, drive, command, args.timeout, args.max_posts)
    write_json(drive / "actions.json", [{"label": args.label, "kind": "turn", "model": args.model, "prompt": args.prompt,
                                        "expected": args.expect, "text": text, "returncode": code,
                                        "timed_out": timed_out, "ok": code == 0 and not timed_out}])
    result = check_drive(drive, args.check)
    emit({"status": result["status"], "drive": str(drive), "failed_checks": [name for name, ok in result["checks"].items() if not ok]})
    return 0 if result["status"] == "PASS" else 1


def load_runner(root):
    path = Path(root) / "run.py"
    sys.path.insert(0, str(path.parent))
    spec = importlib.util.spec_from_file_location("verify_grok_redteam", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


JOURNEYS = {
    "gemini-code": ("gemini-3.8-flash", [
        ("Use your provider-hosted Python code execution tool to calculate the sum of every prime below 10000. Run the code, then report the exact sum. Do not use any client tools.", ["5736396"]),
        ("Using the result from your earlier executed code, add 17 to that sum. Do not run code again or use tools. Answer with the exact integer.", ["5736413"]),
        ("What exact integer did we compute in the previous turn? Do not use tools. Answer with the integer.", ["5736413"]),
    ]),
    "messages-reuse": ("claude-opus-5.5", [
        ("Look up the size of volume finance on cluster alpha using the fleet tools. Quote its returned check token. Do not invent results.", ["VOL_FINANCE_2048"]),
        ("Now look up the size of volume payroll on cluster alpha using the same fleet tool again, without searching again. Quote its returned check token. Do not reuse the previous result.", ["VOL_PAYROLL_2048"]),
    ]),
    "messages-interleave": ("claude-opus-5.5", [
        ("Think carefully between steps, using your thinking rather than narration. First use native tool search to find a fleet tool for looking up monitoring alert A17. Inspect the returned tool schema and think carefully about it before performing a SECOND separate native tool search for a fleet storage tool to look up volume finance on cluster alpha. Do not combine these two queries or skip the second search. After both searches, call the alert lookup tool. Read its returned service, think carefully about what that result implies, then search for and call the wiki runbook tool for that exact service. Quote the exact alert and runbook check tokens. Do not invent results.", ["ALERT_A17_SVM_PAYMENTS", "RUNBOOK_SVM_PAYMENTS_218"]),
    ]),
    "responses-client": ("gpt-6.1-sol", [
        ("Search your available tools for one that can probe a cluster, then call it with cluster vsim and command version. Return the exact text the tool returned.", ["probe ok: cluster=vsim command=version"]),
        ("Without searching or calling any tool, repeat the exact text the cluster probe tool returned earlier in this conversation.", ["probe ok: cluster=vsim command=version"]),
    ]),
    "compaction-local": ("gpt-6.1-sol", [
        ("Search your available tools for the cluster probe capability, then call it with cluster vsim and command version. Return the exact tool output. Do not use any other tools.", ["probe ok: cluster=vsim command=version"]),
        ("/compact Preserve the cluster probe capability and its prior result. Do not call tools while summarizing.", []),
        ("Use native tool search again if needed to find the cluster probe, then call it with cluster vsim and command help. Return the exact new tool output. Do not merely repeat the previous result.", ["probe ok: cluster=vsim command=help"]),
    ]),
    "model-switch": ("gpt-6.1-sol", [
        ("Remember the exact marker VERIFY_GROK_SWITCH_218. Reply with that marker and do not use tools.", ["VERIFY_GROK_SWITCH_218"]),
        ("Repeat the exact marker from the previous user turn. Do not use tools.", ["VERIFY_GROK_SWITCH_218"]),
    ]),
    "baked-windows": ("claude-opus-5.5", []),
}
JOURNEYS["compaction-remote"] = JOURNEYS["compaction-local"]


def acp(args):
    state = state_for(args.run)
    model, prompts = JOURNEYS[args.journey]
    model = args.model or model
    if args.journey.startswith("messages-") and state["fixture"] != "fleet":
        raise ValueError("Messages journeys require --fixture fleet at init")
    if args.journey.startswith("compaction-") and state["profile"] != args.journey:
        raise ValueError("compaction journey requires the matching init --profile")
    if args.journey == "baked-windows" and not state["baked"]:
        raise ValueError("window proof requires init --baked")
    drive = begin_drive(state, args.label or args.journey)
    rt = load_runner(state["redteam_root"])
    write_json(drive / "runner.json", {"path": str(Path(state["redteam_root"]) / "run.py"), "sha256": digest(Path(state["redteam_root"]) / "run.py")})
    actions = []
    session = None
    with Capture(drive / "wire", state["routes"], state["proxy"], str(Path(state["temp_root"]) / "grok-home/ca.pem"), max_posts=args.max_posts, timeout=args.timeout) as capture:
        config = bind_capture(state, capture.port)
        if args.effort:
            if state["baked"]:
                raise ValueError("baked proof must not add semantic model overrides")
            config["model"][model]["reasoning_effort"] = args.effort
            private_write(Path(state["temp_root"]) / "grok-home/config.toml", toml_text(config))
        private_write(drive / "effective-config.toml", toml_text(config))
        env = child_env(state)
        env["FLEET_CALL_LOG"] = str(drive / "mcp-calls.jsonl")

        class Session(rt.AcpSession):
            def call(self, method, params, timeout=None):
                if method == "initialize":
                    record_process(drive, self.proc)
                response = super().call(method, params, timeout)
                if method in ("initialize", "session/new"):
                    write_json(drive / ("acp-new.json" if method == "session/new" else "acp-initialize.json"), response)
                return response

        try:
            with (drive / "runner-output.txt").open("w") as output, redirect_stdout(output):
                session = Session(state["binary"], str(Path(state["temp_root"]) / "grok-home"), str(Path(state["temp_root"]) / "work"), model,
                                  str(drive / "acp.log"), timeout_s=args.timeout, init_timeout_s=args.timeout, set_model_timeout_s=args.timeout, env=env)
                session.start()
                approval, stop = session.prompt("/always-approve on", timeout=30)
                if "error" in approval:
                    raise ValueError("ACP approval setup failed")
                for index, (prompt, expected) in enumerate(prompts):
                    if (args.journey == "gemini-code" and index == 2) or (args.journey == "model-switch" and index == 1):
                        switched = session.set_model(args.to_model)
                        actions.append({"label": "switch", "kind": "switch", "rpc_response": switched, "ok": "result" in switched})
                        if "result" not in switched:
                            break
                    before = len(session.updates)
                    first = capture.counter + 1
                    response, stop = session.prompt(prompt, timeout=args.timeout)
                    text = "".join(update.get("content", {}).get("text", "") for update in session.updates[before:] if update.get("sessionUpdate") == "agent_message_chunk")
                    actions.append({"label": f"turn-{index + 1}", "kind": "compact" if prompt.startswith("/compact") else "turn",
                                    "model": args.to_model if any(action["kind"] == "switch" for action in actions) else model,
                                    "prompt": prompt, "expected": expected, "text": text, "rpc_response": response, "stop": stop,
                                    "start_sequence": first, "end_sequence": capture.counter,
                                    "ok": "result" in response and stop == "end_turn"})
                    write_json(drive / "actions.json", actions)
                    if not actions[-1]["ok"]:
                        break
                if args.journey == "baked-windows":
                    result = check_windows(state, drive, session)
                else:
                    result = None
        finally:
            if session is not None:
                stop_group(session.proc)
                session.log.close()
            write_json(drive / "actions.json", actions)
    scrub_tree(drive)
    if result is None:
        result = check_drive(drive, args.journey)
    emit({"status": result["status"], "drive": str(drive), "failed_checks": [name for name, ok in result["checks"].items() if not ok]})
    return 0 if result["status"] == "PASS" else 1


def check_windows(state, drive, session):
    expected = read_json(Path(state["evidence"]) / "baked-expectations.json")
    entries = read_json(drive / "acp-new.json").get("result", {}).get("models", {}).get("availableModels", [])
    actual = {entry.get("modelId", entry.get("id")): entry.get("_meta", entry.get("meta", {})) for entry in entries}
    checks = {"exact_eleven_rows": set(actual) == set(expected) and len(actual) == 11}
    for model, values in expected.items():
        meta = actual.get(model, {})
        checks[model + "_window_menu"] = meta.get("contextWindows", []) == values["context_windows"]
        checks[model + "_default_window"] = meta.get("totalContextTokens") == values["context_window"]
    selections = []
    for window in expected["claude-opus-5.5"]["context_windows"]:
        response = session.call("session/set_model", {"sessionId": session.session_id, "modelId": "claude-opus-5.5", "_meta": {"contextWindow": window}}, timeout=30)
        selections.append({"contextWindow": window, "response": response})
        checks[f"opus_select_{window}"] = "result" in response
    result = {"status": "PASS" if all(checks.values()) else "FAIL", "checks": checks, "model_meta": actual, "selections": selections}
    write_json(drive / "baked-windows.json", result)
    return result


def models(args):
    state = state_for(args.run)
    drive = begin_drive(state, args.label)
    code, timed_out, text = captured_command(state, drive, [state["binary"], "models"], args.timeout)
    ids = re.findall(r"^\s+[-*] (\S+?)(?: \(default\))?$", text, re.M)
    checks = {"exit_zero": code == 0 and not timed_out, "model_rows_present": bool(ids)}
    if state["baked"]:
        checks["exact_eleven_baked_ids"] = len(ids) == 11 and set(ids) == set(read_json(Path(args.run) / "baked-expectations.json"))
        checks["folded_1m_aliases_absent"] = not any(model.endswith("-1m") for model in ids)
    result = {"status": "PASS" if all(checks.values()) else "FAIL", "checks": checks, "ids": ids}
    write_json(drive / "models.json", result)
    emit(result)
    return 0 if result["status"] == "PASS" else 1


def configure(args):
    state = state_for(args.run)
    if state["baked"]:
        raise ValueError("baked mode forbids semantic row mutations")
    seed_path = Path(args.run) / "seed.json"
    config = read_json(seed_path)
    before = config["model"][args.model].get(args.key)
    value = json.loads(args.value)
    serialized = json.dumps(value).encode()
    if Redactor().scrub(serialized) != serialized:
        raise ValueError("configuration control contains credential material")
    if value is None:
        config["model"][args.model].pop(args.key, None)
    else:
        config["model"][args.model][args.key] = value
    write_json(seed_path, config)
    private_write(Path(args.run) / "seed.toml", toml_text(config))
    with (Path(args.run) / "config-changes.jsonl").open("a") as stream:
        stream.write(json.dumps({"model": args.model, "key": args.key, "before": before, "after": value}) + "\n")
    private_write(Path(state["temp_root"]) / "grok-home/config.toml", toml_text(config))
    emit({"status": "CONFIGURED", "model": args.model, "key": args.key})
    return 0


def redteam(args):
    state = state_for(args.run)
    root = Path(state["redteam_root"])
    missing = [name for name in ROSTER if not (root / "cases" / (name + ".json")).is_file()]
    if missing:
        raise ValueError("redteam root is missing cases: " + ", ".join(missing))
    cases = [read_json(root / "cases" / (name + ".json")) for name in ROSTER]
    bindings = []
    for name, case in zip(ROSTER, cases):
        case["cwd"] = str(Path(state["temp_root"]) / "work")
        patch = case.setdefault("config_patch", {})
        if any(key.startswith("mcp_servers/refprobe/") for key in patch):
            patch["mcp_servers/refprobe/command"] = sys.executable
            patch["mcp_servers/refprobe/args"] = [str(SKILL / "fixtures/refprobe_mcp.py")]
        bindings.append({"file": str(root / "cases" / (name + ".json")), "sha256": digest(root / "cases" / (name + ".json")),
                         "id": case["id"], "cwd": case["cwd"]})
    write_json(Path(args.run) / "redteam-roster.json", {"runner": str(root / "run.py"), "runner_sha256": digest(root / "run.py"), "cases": bindings,
                                                      "adapter_changes": ["case cwd to owned isolated work", "refprobe command and args to bundled fixture"]})
    if not args.execute:
        emit({"status": "READY", "case_count": len(cases), "runner": str(root / "run.py"), "live_calls": 0})
        return 0
    config = read_json(Path(args.run) / "seed.json")
    private_write(Path(state["temp_root"]) / "grok-home/config.toml", toml_text(config))
    rt = load_runner(root)
    original_env = rt.build_env

    def isolated_env(home, extra_unset=None, credential_names=None):
        env = original_env(home, extra_unset, credential_names)
        os_home = Path(home) / "os-home"
        temporary = Path(home) / "tmp"
        os_home.mkdir(mode=0o700, exist_ok=True)
        temporary.mkdir(mode=0o700, exist_ok=True)
        env.update(HOME=str(os_home), TMPDIR=str(temporary), CARGO_HOME=state["cargo_home"], RUSTUP_HOME=state["rustup_home"],
                   GROK_EXTRA_CA_BUNDLE=str(Path(state["temp_root"]) / "grok-home/ca.pem"),
                   SSL_CERT_FILE=str(Path(state["temp_root"]) / "grok-home/ca.pem"))
        return env

    rt.build_env = isolated_env
    rt.load_cases = lambda _args: cases
    output = Path(args.run) / "redteam"
    if output.exists():
        raise ValueError("redteam output already exists; use a new run name")
    output.mkdir(mode=0o700)
    previous_ca = os.environ.get("GROK_EXTRA_CA_BUNDLE")
    previous_ssl = os.environ.get("SSL_CERT_FILE")
    os.environ["GROK_EXTRA_CA_BUNDLE"] = str(Path(state["temp_root"]) / "grok-home/ca.pem")
    os.environ["SSL_CERT_FILE"] = os.environ["GROK_EXTRA_CA_BUNDLE"]
    try:
        with (output / "runner-output.txt").open("w") as stream, redirect_stdout(stream):
            code = rt.main(["--bin", state["binary"], "--budget", str(args.budget), "--live-home", str(Path(state["temp_root"]) / "grok-home"), "--out", str(output), "--keep-home"])
    finally:
        for name, before in (("GROK_EXTRA_CA_BUNDLE", previous_ca), ("SSL_CERT_FILE", previous_ssl)):
            if before is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = before
        scrub_tree(output)
    emit({"status": "PASS" if code == 0 else "FAIL", "returncode": code, "report": str(output), "case_count": len(cases)})
    return code


def cleanup(args):
    state = state_for(args.run, require_home=False)
    run = Path(state["evidence"])
    if not state.get("cleaned"):
        state_for(run)
        for record in (run / "drives").glob("*/process.json"):
            owned = read_json(record)
            helper = owned.get("helper_pid")
            if helper != os.getpid() and owned.get("helper_start_token") and start_token(helper) == owned["helper_start_token"]:
                raise ValueError("a drive is still running; cleanup must not race it")
            pid = owned["pid"]
            if owned.get("start_token") and start_token(pid) == owned["start_token"]:
                if os.getpgid(pid) != pid:
                    raise ValueError("owned PID no longer has its original process group")
                os.killpg(pid, signal.SIGTERM)
                deadline = time.monotonic() + 3
                while start_token(pid) == owned["start_token"] and time.monotonic() < deadline:
                    time.sleep(0.05)
                if start_token(pid) == owned["start_token"]:
                    os.killpg(pid, signal.SIGKILL)
        root = Path(state["temp_root"])
        if (root / "grok-home/config.toml").exists():
            private_write(run / "last-config.toml", (root / "grok-home/config.toml").read_bytes())
        shutil.rmtree(root)
        state["cleaned"] = True
        write_json(run / "state.json", state)
    scrub_tree(run)
    result = {"status": "CLEANED", "temp_root_removed": not Path(state["temp_root"]).exists(),
              "evidence_survives": (run / "state.json").is_file() and (run / "seed.toml").is_file(),
              "source_config_unchanged": digest(state["source_config"]) == state["source_config_sha256"],
              "binary_unchanged": digest(state["binary"]) == state["binary_sha256"]}
    write_json(run / "cleanup.json", result)
    emit(result)
    return 0 if all(value for key, value in result.items() if key != "status") else 1


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description="Drive an installed grok binary in an owned temporary home; never build it.")
    commands = parser.add_subparsers(dest="command", required=True)
    init = commands.add_parser("init")
    init.add_argument("--name", required=True)
    init.add_argument("--evidence-dir", default=str(Path.home() / "grok-verify-evidence"))
    init.add_argument("--binary", default=os.environ.get("VERIFY_GROK_BIN", str(Path.home() / ".local/bin/grok")))
    init.add_argument("--config", default=os.environ.get("VERIFY_GROK_CONFIG", str(Path.home() / ".grok/config.toml")))
    init.add_argument("--ca", default=os.environ.get("VERIFY_GROK_CA_BUNDLE", os.environ.get("GROK_EXTRA_CA_BUNDLE", str(Path.home() / ".config/grok-ca/redacted.invalid-chain.pem"))))
    init.add_argument("--proxy", default=PROXY)
    init.add_argument("--expected-version", default=EXPECTED_VERSION)
    init.add_argument("--redteam-root")
    init.add_argument("--temp-parent", default="/tmp")
    init.add_argument("--fixture", choices=("none", "refprobe", "fleet"), default="refprobe")
    init.add_argument("--profile", choices=("default", "compaction-local", "compaction-remote"), default="default")
    init.add_argument("--baked", action="store_true")
    init.add_argument("--without-code-execution", metavar="MODEL")
    commands.add_parser("doctor").add_argument("--run", type=Path, required=True)
    cli = commands.add_parser("headless")
    cli.add_argument("--run", type=Path, required=True)
    cli.add_argument("--label", required=True)
    cli.add_argument("--model", required=True)
    cli.add_argument("--prompt", required=True)
    cli.add_argument("--continue", dest="continue_session", action="store_true")
    cli.add_argument("--expect", action="append", default=[])
    cli.add_argument("--effort")
    cli.add_argument("--check", choices=("transport", "gemini-declaration"), default="transport")
    cli.add_argument("--max-turns", type=int, default=6)
    cli.add_argument("--max-posts", type=int, default=12)
    cli.add_argument("--timeout", type=int, default=180)
    protocol = commands.add_parser("acp")
    protocol.add_argument("--run", type=Path, required=True)
    protocol.add_argument("--journey", choices=tuple(JOURNEYS), required=True)
    protocol.add_argument("--label")
    protocol.add_argument("--model")
    protocol.add_argument("--to-model", default="claude-opus-5.5")
    protocol.add_argument("--effort")
    protocol.add_argument("--timeout", type=int, default=180)
    protocol.add_argument("--max-posts", type=int, default=12)
    listing = commands.add_parser("models")
    listing.add_argument("--run", type=Path, required=True)
    listing.add_argument("--label", default="models")
    listing.add_argument("--timeout", type=int, default=90)
    control = commands.add_parser("configure")
    control.add_argument("--run", type=Path, required=True)
    control.add_argument("--model", required=True)
    control.add_argument("--key", choices=("server_tools", "reasoning_effort", "supports_search_tool", "max_completion_tokens", "deferred_tools"), required=True)
    control.add_argument("--value", required=True, help="JSON scalar; null removes the key")
    battery = commands.add_parser("redteam")
    battery.add_argument("--run", type=Path, required=True)
    battery.add_argument("--execute", action="store_true", help="spend live calls on exactly the nine-case roster")
    battery.add_argument("--budget", type=int, default=80)
    inspect = commands.add_parser("evidence")
    inspect.add_argument("--run", type=Path, required=True)
    inspect.add_argument("--label")
    inspect.add_argument("--check", choices=CHECKS)
    commands.add_parser("cleanup").add_argument("--run", type=Path, required=True)
    scan = commands.add_parser("sweep")
    scan.add_argument("paths", nargs="+", type=Path)
    args = parser.parse_args()
    if hasattr(args, "run"):
        args.run = args.run.expanduser().resolve()
    for name in ("timeout", "max_posts", "max_turns", "budget"):
        if hasattr(args, name) and getattr(args, name) <= 0:
            parser.error(name.replace("_", "-") + " must be positive")
    try:
        if args.command == "evidence":
            state = state_for(args.run, require_home=False)
            drive = args.run / "drives" / (args.label or state["latest_drive"])
            previous = read_json(drive / "evidence.json") if (drive / "evidence.json").exists() else {}
            result = check_drive(drive, args.check or previous.get("check", "transport"))
            emit({"status": result["status"], "primary_requests": len(result["primary_requests"]),
                  "excluded_side_requests": len(result["excluded_side_requests"]), "failed_checks": [name for name, ok in result["checks"].items() if not ok]})
            return 0 if result["status"] == "PASS" else 1
        if args.command == "sweep":
            result = sweep(args.paths)
            emit(result)
            return 1 if result["hit_files"] else 0
        return {"init": initialize, "doctor": doctor, "headless": headless, "acp": acp, "models": models,
                "configure": configure, "redteam": redteam, "cleanup": cleanup}[args.command](args)
    except KeyboardInterrupt:
        emit({"status": "CANCELLED"})
        return 130
    except Exception as failure:
        emit({"status": "FAIL", "category": type(failure).__name__, "reason": str(failure)})
        if args.command == "init":
            run = Path(args.evidence_dir).expanduser().resolve() / args.name
            if getattr(args, "created_run", False) and (run / "state.json").is_file():
                cleanup(argparse.Namespace(run=run))
        return 1


if __name__ == "__main__":
    def cancelled(_signal, _frame):
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, cancelled)
    raise SystemExit(main())
