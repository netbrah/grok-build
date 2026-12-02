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

from capture import Capture, origin_prefix
from common import (Redactor, child_env, digest, outside_git, private_write, read_json,
                    safe_base, sanitized_config, scrub_tree, sweep, toml_text, write_json)
from evidence import CHECKS, check_drive
from profiles import (load_profile, post_budget, profile_defaults, profile_source,
                      require_live_profile, role_model, shell_variables)

SKILL = Path(__file__).resolve().parents[1]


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


def runner_root(selected):
    if selected is None:
        return None
    path = Path(selected).expanduser().resolve()
    if not (path / "run.py").is_file():
        raise ValueError("the profile's redteam root has no run.py; adapt the profile or supply --redteam-root")
    return str(path)


def bind_capture(state, port):
    config = read_json(Path(state["evidence"]) / "seed.json")
    for name, row in config["model"].items():
        parsed = urllib.parse.urlsplit(row["base_url"])
        origin = parsed.scheme + "://" + parsed.netloc
        row["base_url"] = f"http://127.0.0.1:{port}" + origin_prefix(origin) + state["row_base_paths"][name]
    if not state["baked"]:
        path = urllib.parse.urlsplit(state["environment"]["catalogue_base_url"]).path
        config["endpoints"]["models_base_url"] = f"http://127.0.0.1:{port}" + origin_prefix(state["catalogue_origin"]) + path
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
    environment = load_profile(args.profile)
    paths = environment["paths"]
    def selected(name, override=None, required=False):
        value = override or paths.get(name)
        if required and not value:
            raise ValueError(f"profile path {name} is unresolved; adapt the profile or supply an override")
        return Path(value).expanduser().resolve(strict=True) if value else None

    binary = selected("binary", args.binary, required=True)
    source = selected("config", args.config, required=True)
    ca = selected("ca", args.ca)
    if environment["kind"] == "first-party" and ca is not None:
        raise ValueError("the first-party template uses system TLS trust, not a proxy CA bundle")
    if ca:
        ssl.create_default_context(cafile=str(ca))
    version = subprocess.check_output([str(binary), "--version"], text=True, timeout=15).strip()
    expected_version = args.expected_version or environment["expected_version"]
    if expected_version and version != expected_version:
        raise ValueError("installed binary version differs from the environment profile")
    expected_sha = environment.get("expected_binary_sha256")
    if expected_sha and digest(binary) != expected_sha:
        raise ValueError("installed binary SHA differs from the environment profile")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", args.name):
        raise ValueError("run name must be a short filesystem label")
    evidence_parent = args.evidence_dir or paths["evidence_root"]
    if not evidence_parent:
        raise ValueError("profile evidence path is unresolved")
    evidence = Path(evidence_parent).expanduser().resolve() / args.name
    args.created_path = evidence
    temporary_parent = args.temp_parent or paths["temp_parent"]
    if not temporary_parent or not outside_git(temporary_parent) or not outside_git(evidence):
        raise ValueError("profile temp/evidence paths must be resolved and outside Git")
    selected_runner = runner_root(args.redteam_root or paths.get("redteam_root"))
    if args.baked and not environment["baked_allowed"]:
        raise ValueError("baked catalogue proof is not part of this environment profile")
    if args.scenario != "default" and environment["kind"] != "proxy":
        raise ValueError("full compaction scenarios require the proxy profile")
    evidence.mkdir(parents=True, mode=0o700)
    args.created_run = True
    root = Path(tempfile.mkdtemp(prefix="verify-grok-", dir=temporary_parent)).resolve()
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
    ca_path = None
    if ca:
        ca_path = str(root / "grok-home/ca.pem")
        shutil.copyfile(ca, ca_path)
        Path(ca_path).chmod(0o600)
    baked = read_json(selected("baked_catalog", required=True)) if args.baked else None
    prepared = profile_source(environment, tomllib.loads(source.read_text()))
    config, routes = sanitized_config(prepared, baked["models"] if baked else None, defaults=profile_defaults(environment))
    config["endpoints"].update(environment["disabled_catalogue_endpoints"])
    config["features"]["remote_compaction_v2"] = environment["kind"] == "proxy"
    if args.without_code_execution:
        if args.baked:
            raise ValueError("negative config mutations cannot be combined with baked mode")
        config["model"][args.without_code_execution].pop("server_tools", None)
    if args.scenario in ("compaction-local", "compaction-remote"):
        row = config["model"][environment["roles"]["openai"]]
        row.update(deferred_tools="read_file", reasoning_effort="low")
        if args.scenario == "compaction-local":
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
    write_json(evidence / "environment.json", environment)
    if baked:
        write_json(evidence / "baked-expectations.json", {row["id"]: {"context_window": row["context_window"], "context_windows": row.get("context_windows", [])} for row in baked["models"]})
    state = {"owner": owner, "evidence": str(evidence), "temp_root": str(root), "operator_home": str(Path.home().resolve()),
             "source_config": str(source), "source_config_sha256": digest(source), "binary": str(binary),
             "binary_sha256": digest(binary), "version": version, "ca_path": ca_path,
             "ca_sha256": digest(ca) if ca else None, "catalogue_origin": safe_base(environment["catalogue_origin"]), "routes": routes,
             "row_base_paths": {name: urllib.parse.urlsplit(row["base_url"]).path for name, row in config["model"].items()},
             "cargo_home": paths["cargo_home"], "rustup_home": paths["rustup_home"],
             "redteam_root": selected_runner, "baked": args.baked, "fixture": args.fixture,
             "profile": environment["id"], "environment": environment, "scenario": args.scenario,
             "allow_unverified": args.allow_unverified, "cleaned": False,
             "helper_sha256": {name: digest(SKILL / "helpers" / name) for name in ("common.py", "capture.py", "evidence.py", "profiles.py", "verify_grok.py")}}
    write_json(evidence / "state.json", state)
    emit({"status": "READY", "profile": state["profile"], "profile_status": environment["status"], "run": str(evidence),
          "temp_root": str(root), "binary_sha256": state["binary_sha256"]})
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
              "home_outside_git": outside_git(root),
              "Cargo_and_Rustup_homes_pinned": root not in Path(env["CARGO_HOME"]).parents and root not in Path(env["RUSTUP_HOME"]).parents}
    if state["ca_path"]:
        checks["CA_matches"] = digest(state["ca_path"]) == state["ca_sha256"]
    else:
        checks["system_TLS_no_extra_CA"] = "GROK_EXTRA_CA_BUNDLE" not in env and "SSL_CERT_FILE" not in env
    names = state["environment"]["required_credentials"]
    checks.update({name + "_present": bool(os.environ.get(name)) for name in names})
    statuses = {}
    if not args.offline:
        require_live_profile(state)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=state["ca_path"])))
        for spec in state["environment"]["doctor_requests"]:
            name = spec["name"]
            if not os.environ.get(spec["credential"]):
                checks[name + "_reachable_and_authenticated"] = False
                continue
            key = os.environ[spec["credential"]].split("key=", 1)[-1]
            headers = {header: value.format(credential=key) for header, value in spec["headers"].items()}
            request = urllib.request.Request(spec["url"], headers=headers)
            try:
                with opener.open(request, timeout=20) as response:
                    statuses[name] = response.status
                    payload = json.loads(response.read(8_000_000))
                    checks[name + "_reachable_and_authenticated"] = response.status == 200 and isinstance(payload.get("data"), list) and bool(payload["data"])
            except (OSError, ValueError) as failure:
                checks[name + "_reachable_and_authenticated"] = False
                statuses[name] = getattr(failure, "code", None)
    result = {"status": ("OFFLINE-PASS" if args.offline else "PASS") if all(checks.values()) else "FAIL", "checks": checks,
              "profile": state["profile"], "profile_status": state["environment"]["status"], "offline": args.offline,
              "binary": state["binary"], "binary_sha256": state["binary_sha256"], "version": version,
              "metadata_statuses": statuses, "HOME": env["HOME"], "GROK_HOME": env["GROK_HOME"],
              "CARGO_HOME": env["CARGO_HOME"], "RUSTUP_HOME": env["RUSTUP_HOME"]}
    write_json(Path(args.run) / "doctor.json", result)
    emit(result)
    return 0 if all(checks.values()) else 1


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
    with Capture(drive / "wire", state["routes"], state["catalogue_origin"], state["ca_path"], max_posts=max_posts, timeout=timeout) as capture:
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
    require_live_profile(state)
    model = role_model(state, "smoke", args.model)
    budget = post_budget(state, args.max_posts, "headless")
    turns = args.max_turns or state["environment"]["budgets"]["max_turns"]
    if turns > state["environment"]["budgets"]["max_turns"]:
        raise ValueError("requested agent-turn limit exceeds the environment profile")
    timeout = args.timeout or state["environment"]["budgets"]["timeout"]
    drive = begin_drive(state, args.label)
    command = [state["binary"], "-m", model, "-p", args.prompt, "--no-subagents", "--disable-web-search",
               "--max-turns", str(turns), "--always-approve"]
    if args.continue_session:
        command.append("-c")
    if args.effort:
        command.extend(["--reasoning-effort", args.effort])
    code, timed_out, text = captured_command(state, drive, command, timeout, budget)
    write_json(drive / "actions.json", [{"label": args.label, "kind": "turn", "model": model, "prompt": args.prompt,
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
    "gemini-code": ("gemini", [
        ("Use your provider-hosted Python code execution tool to calculate the sum of every prime below 10000. Run the code, then report the exact sum. Do not use any client tools.", ["5736396"]),
        ("Using the result from your earlier executed code, add 17 to that sum. Do not run code again or use tools. Answer with the exact integer.", ["5736413"]),
        ("What exact integer did we compute in the previous turn? Do not use tools. Answer with the integer.", ["5736413"]),
    ]),
    "messages-reuse": ("messages_search", [
        ("Look up the size of volume finance on cluster alpha using the fleet tools. Quote its returned check token. Do not invent results.", ["VOL_FINANCE_2048"]),
        ("Now look up the size of volume payroll on cluster alpha using the same fleet tool again, without searching again. Quote its returned check token. Do not reuse the previous result.", ["VOL_PAYROLL_2048"]),
    ]),
    "messages-interleave": ("messages_search", [
        ("Think carefully between steps, using your thinking rather than narration. First use native tool search to find a fleet tool for looking up monitoring alert A17. Inspect the returned tool schema and think carefully about it before performing a SECOND separate native tool search for a fleet storage tool to look up volume finance on cluster alpha. Do not combine these two queries or skip the second search. After both searches, call the alert lookup tool. Read its returned service, think carefully about what that result implies, then search for and call the wiki runbook tool for that exact service. Quote the exact alert and runbook check tokens. Do not invent results.", ["ALERT_A17_SVM_PAYMENTS", "RUNBOOK_SVM_PAYMENTS_218"]),
    ]),
    "responses-client": ("responses_search", [
        ("Search your available tools for one that can probe a cluster, then call it with cluster vsim and command version. Return the exact text the tool returned.", ["probe ok: cluster=vsim command=version"]),
        ("Without searching or calling any tool, repeat the exact text the cluster probe tool returned earlier in this conversation.", ["probe ok: cluster=vsim command=version"]),
    ]),
    "compaction-local": ("openai", [
        ("Search your available tools for the cluster probe capability, then call it with cluster vsim and command version. Return the exact tool output. Do not use any other tools.", ["probe ok: cluster=vsim command=version"]),
        ("/compact Preserve the cluster probe capability and its prior result. Do not call tools while summarizing.", []),
        ("Use native tool search again if needed to find the cluster probe, then call it with cluster vsim and command help. Return the exact new tool output. Do not merely repeat the previous result.", ["probe ok: cluster=vsim command=help"]),
    ]),
    "model-switch": ("switch_from", [
        ("Remember the exact marker VERIFY_GROK_SWITCH_218. Reply with that marker and do not use tools.", ["VERIFY_GROK_SWITCH_218"]),
        ("Repeat the exact marker from the previous user turn. Do not use tools.", ["VERIFY_GROK_SWITCH_218"]),
    ]),
    "baked-windows": ("baked_windows", []),
}
JOURNEYS["compaction-remote"] = JOURNEYS["compaction-local"]


def acp(args):
    state = state_for(args.run)
    require_live_profile(state)
    if args.journey not in state["environment"]["enabled_journeys"]:
        raise ValueError("this journey is not enabled in the environment profile; use its documented lighter variant")
    if not state["redteam_root"]:
        raise ValueError("ACP needs the profile's compatible run.py; adapt that path or use headless mode")
    role, prompts = JOURNEYS[args.journey]
    model = role_model(state, role, args.model)
    to_model = role_model(state, "switch_to", args.to_model)
    args.max_posts = post_budget(state, args.max_posts, "acp")
    args.timeout = args.timeout or state["environment"]["budgets"]["timeout"]
    if args.journey.startswith("messages-") and state["fixture"] != "fleet":
        raise ValueError("Messages journeys require --fixture fleet at init")
    if args.journey.startswith("compaction-") and state["scenario"] != args.journey:
        raise ValueError("compaction journey requires the matching init --scenario")
    if args.journey == "baked-windows" and not state["baked"]:
        raise ValueError("window proof requires init --baked")
    drive = begin_drive(state, args.label or args.journey)
    rt = load_runner(state["redteam_root"])
    write_json(drive / "runner.json", {"path": str(Path(state["redteam_root"]) / "run.py"), "sha256": digest(Path(state["redteam_root"]) / "run.py")})
    actions = []
    session = None
    with Capture(drive / "wire", state["routes"], state["catalogue_origin"], state["ca_path"], max_posts=args.max_posts, timeout=args.timeout) as capture:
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
                        switched = session.set_model(to_model)
                        actions.append({"label": "switch", "kind": "switch", "model": to_model, "rpc_response": switched, "ok": "result" in switched})
                        if "result" not in switched:
                            break
                    before = len(session.updates)
                    first = capture.counter + 1
                    response, stop = session.prompt(prompt, timeout=args.timeout)
                    text = "".join(update.get("content", {}).get("text", "") for update in session.updates[before:] if update.get("sessionUpdate") == "agent_message_chunk")
                    actions.append({"label": f"turn-{index + 1}", "kind": "compact" if prompt.startswith("/compact") else "turn",
                                    "model": to_model if any(action["kind"] == "switch" for action in actions) else model,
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
    model = role_model(state, "baked_windows")
    for window in expected[model]["context_windows"]:
        response = session.call("session/set_model", {"sessionId": session.session_id, "modelId": model, "_meta": {"contextWindow": window}}, timeout=30)
        selections.append({"contextWindow": window, "response": response})
        checks[f"select_{window}"] = "result" in response
    result = {"status": "PASS" if all(checks.values()) else "FAIL", "checks": checks, "model_meta": actual, "selections": selections}
    write_json(drive / "baked-windows.json", result)
    return result


def models(args):
    state = state_for(args.run)
    require_live_profile(state)
    drive = begin_drive(state, args.label)
    code, timed_out, text = captured_command(state, drive, [state["binary"], "models"], args.timeout, post_budget(state, None, "headless"))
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
    if state["environment"]["kind"] != "proxy" or not state["redteam_root"]:
        raise ValueError("the full regression roster requires the proxy environment and its case tree")
    roster = state["environment"]["regression_cases"]
    root = Path(state["redteam_root"])
    missing = [name for name in roster if not (root / "cases" / (name + ".json")).is_file()]
    if missing:
        raise ValueError("redteam root is missing cases: " + ", ".join(missing))
    cases = [read_json(root / "cases" / (name + ".json")) for name in roster]
    bindings = []
    for name, case in zip(roster, cases):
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
    require_live_profile(state)
    maximum = state["environment"]["budgets"]["regression"]
    args.budget = args.budget if args.budget is not None else maximum
    if not 0 < args.budget <= maximum:
        raise ValueError("regression budget exceeds the environment profile")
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
    profile = commands.add_parser("profile", help="read an explicit environment profile; never print credential values")
    profile.add_argument("--profile", required=True)
    profile.add_argument("--shell", action="store_true", help="export public paths/model roles only")
    init = commands.add_parser("init")
    init.add_argument("--profile", required=True)
    init.add_argument("--name", required=True)
    init.add_argument("--evidence-dir")
    init.add_argument("--binary")
    init.add_argument("--config")
    init.add_argument("--ca")
    init.add_argument("--expected-version")
    init.add_argument("--redteam-root")
    init.add_argument("--temp-parent")
    init.add_argument("--fixture", choices=("none", "refprobe", "fleet"), default="refprobe")
    init.add_argument("--scenario", choices=("default", "compaction-local", "compaction-remote"), default="default")
    init.add_argument("--allow-unverified", action="store_true")
    init.add_argument("--baked", action="store_true")
    init.add_argument("--without-code-execution", metavar="MODEL")
    diagnostics = commands.add_parser("doctor")
    diagnostics.add_argument("--run", type=Path, required=True)
    diagnostics.add_argument("--offline", action="store_true")
    cli = commands.add_parser("headless")
    cli.add_argument("--run", type=Path, required=True)
    cli.add_argument("--label", required=True)
    cli.add_argument("--model", help="defaults to the environment profile's smoke role")
    cli.add_argument("--prompt", required=True)
    cli.add_argument("--continue", dest="continue_session", action="store_true")
    cli.add_argument("--expect", action="append", default=[])
    cli.add_argument("--effort")
    cli.add_argument("--check", choices=("transport", "gemini-declaration"), default="transport")
    cli.add_argument("--max-turns", type=int)
    cli.add_argument("--max-posts", type=int)
    cli.add_argument("--timeout", type=int)
    protocol = commands.add_parser("acp")
    protocol.add_argument("--run", type=Path, required=True)
    protocol.add_argument("--journey", choices=tuple(JOURNEYS), required=True)
    protocol.add_argument("--label")
    protocol.add_argument("--model")
    protocol.add_argument("--to-model")
    protocol.add_argument("--effort")
    protocol.add_argument("--timeout", type=int)
    protocol.add_argument("--max-posts", type=int)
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
    battery.add_argument("--budget", type=int)
    inspect = commands.add_parser("evidence")
    inspect.add_argument("--run", type=Path, required=True)
    inspect.add_argument("--label")
    inspect.add_argument("--check", choices=CHECKS)
    commands.add_parser("cleanup").add_argument("--run", type=Path, required=True)
    scan = commands.add_parser("sweep")
    scan.add_argument("--profile", required=True)
    scan.add_argument("paths", nargs="+", type=Path)
    args = parser.parse_args()
    if hasattr(args, "run"):
        args.run = args.run.expanduser().resolve()
    for name in ("timeout", "max_posts", "max_turns", "budget"):
        if getattr(args, name, None) is not None and getattr(args, name) <= 0:
            parser.error(name.replace("_", "-") + " must be positive")
    try:
        if args.command == "profile":
            environment = load_profile(args.profile)
            if args.shell:
                print(Redactor().scrub(shell_variables(environment)).decode())
            else:
                emit({"id": environment["id"], "status": environment["status"], "kind": environment["kind"],
                      "file": environment["file"], "file_sha256": environment["file_sha256"],
                      "paths": environment["paths"], "roles": environment["roles"], "budgets": environment["budgets"],
                      "credential_presence": {name: bool(os.environ.get(name)) for name in environment["required_credentials"]},
                      "unresolved_paths": environment["unresolved_paths"]})
            return 0
        if args.command == "evidence":
            state = state_for(args.run, require_home=False)
            drive = args.run / "drives" / (args.label or state["latest_drive"])
            previous = read_json(drive / "evidence.json") if (drive / "evidence.json").exists() else {}
            result = check_drive(drive, args.check or previous.get("check", "transport"))
            emit({"status": result["status"], "primary_requests": len(result["primary_requests"]),
                  "excluded_side_requests": len(result["excluded_side_requests"]), "failed_checks": [name for name, ok in result["checks"].items() if not ok]})
            return 0 if result["status"] == "PASS" else 1
        if args.command == "sweep":
            result = sweep(args.paths, load_profile(args.profile)["required_credentials"])
            emit(result)
            return 1 if result["hit_files"] else 0
        return {"init": initialize, "doctor": doctor, "headless": headless, "acp": acp, "models": models,
                "configure": configure, "redteam": redteam, "cleanup": cleanup}[args.command](args)
    except KeyboardInterrupt:
        emit({"status": "CANCELLED"})
        return 130
    except Exception as failure:
        emit({"status": "FAIL", "category": type(failure).__name__, "reason": str(failure)})
        if args.command == "init" and getattr(args, "created_run", False):
            run = args.created_path
            if (run / "state.json").is_file():
                cleanup(argparse.Namespace(run=run))
        return 1


if __name__ == "__main__":
    def cancelled(_signal, _frame):
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, cancelled)
    raise SystemExit(main())
