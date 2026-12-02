import hashlib
import json
import os
from pathlib import Path
import re
import tempfile
import tomllib
from urllib.parse import urlsplit

ROW_FIELDS = set("api_backend auth_scheme auto_compact_threshold_percent base_url cache_ttl "
                 "context_window context_windows deferred_tools description env_key env_http_headers "
                 "extra_headers max_completion_tokens model model_family multi_agent_v2 name "
                 "reasoning_effort reasoning_efforts server_tools strict_responses_input "
                 "supports_backend_search supports_reasoning_effort supports_search_tool tool_search_variants".split())
PUBLIC_HEADERS = {"anthropic-beta", "anthropic-version", "x-codex-beta-features", "x-grok-api-version"}
SECRET_SHAPES = re.compile(
    rb"(?i)(?<![a-z0-9])sk[-_][a-z0-9_-]{16,}|"
    rb"eyJ[a-z0-9_-]+\.[a-z0-9_-]+\.[a-z0-9_-]+|"
    rb"bearer\s+[a-z0-9_+./=-]{32,}")


def digest(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def private_write(path, data):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    path.write_bytes(data.encode() if isinstance(data, str) else data)
    path.chmod(0o600)


def write_json(path, value):
    private_write(path, json.dumps(value, indent=2, ensure_ascii=False) + "\n")


def read_json(path):
    return json.loads(Path(path).read_text())


def toml_text(value):
    def key_text(key):
        return key if re.fullmatch(r"[A-Za-z0-9_-]+", key) else json.dumps(key)

    def scalar(item):
        if isinstance(item, bool):
            return str(item).lower()
        if isinstance(item, (str, int, float)):
            return json.dumps(item, ensure_ascii=False)
        if isinstance(item, list):
            return "[" + ", ".join(scalar(child) for child in item) + "]"
        if isinstance(item, dict):
            return "{" + ", ".join(key_text(key) + " = " + scalar(child)
                                   for key, child in item.items()) + "}"
        raise ValueError("unsupported sanitized TOML value")

    def table(item, parts):
        lines = ["[" + ".".join(key_text(part) for part in parts) + "]"] if parts else []
        lines.extend(key_text(key) + " = " + scalar(child)
                     for key, child in item.items() if not isinstance(child, dict))
        for key, child in item.items():
            if isinstance(child, dict):
                lines.extend(table(child, parts + [key]))
        return lines

    text = "\n".join(table(value, [])) + "\n"
    if tomllib.loads(text) != value:
        raise ValueError("sanitized configuration did not round-trip")
    return text


def outside_git(path):
    return not any((parent / ".git").exists()
                   for parent in (Path(path).resolve(), *Path(path).resolve().parents))


def safe_base(value):
    parsed = urlsplit(value)
    if parsed.scheme not in ("http", "https") or not parsed.hostname or parsed.username or parsed.password or parsed.query or parsed.fragment:
        raise ValueError("base URL must be an HTTP origin/path without credentials or query")
    if parsed.scheme == "http" and parsed.hostname not in ("localhost", "127.0.0.1", "::1"):
        raise ValueError("non-loopback routes require HTTPS")
    return value.rstrip("/")


def credential_values():
    values = []
    for name, value in os.environ.items():
        if name == "GROK_DIRECT_PLACEHOLDER_KEY" or not re.search(r"TOKEN|KEY|SECRET|PASS|AUTH|CRED|PAT|COOKIE|PRIVATE|SESSION", name, re.I):
            continue
        if len(value) < 12 or "PATH" in name.upper() or value.startswith(("/", "~/")):
            continue
        values.extend([value, value.removeprefix("Bearer ").removeprefix("Basic "), value.split("key=", 1)[-1]])
    return sorted(set(value.encode() for value in values if len(value) >= 12), key=len, reverse=True)


class Redactor:
    def __init__(self):
        self.values = credential_values()

    def scrub(self, data):
        data = data.encode() if isinstance(data, str) else data
        for value in self.values:
            data = data.replace(value, b"[credential-redacted]")
        return SECRET_SHAPES.sub(b"[credential-redacted]", data)


def sanitized_config(source, baked_rows=None, *, defaults):
    redactor = Redactor()
    endpoints = source.get("endpoints", {})
    original_base = safe_base(endpoints.get("models_base_url", defaults["catalogue_base_url"]))
    rows = {}
    routes = {}
    originals = ({row["id"]: row for row in baked_rows} if baked_rows is not None
                 else source.get("model", {}))
    for name, original in originals.items():
        if baked_rows is None:
            row = {key: value for key, value in original.items() if key in ROW_FIELDS}
            row["extra_headers"] = {key: value for key, value in row.get("extra_headers", {}).items()
                                    if key.lower() in PUBLIC_HEADERS}
            encoded = json.dumps(row).encode()
            if redactor.scrub(encoded) != encoded:
                raise ValueError("a retained model field contains a credential; refusing to seed it")
        else:
            row = {}
        base = safe_base(original.get("base_url", original_base))
        key = original.get("env_key", endpoints.get("default_env_key", defaults["default_env_key"]))
        if baked_rows is not None:
            key = defaults["default_env_key"]
        if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", key):
            raise ValueError("env_key must name an environment variable")
        row.update(base_url=base, env_key=key)
        variables = [key, *original.get("env_http_headers", {}).values()]
        if not all(re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", variable) for variable in variables):
            raise ValueError("env_http_headers must name environment variables")
        rows[name] = row
        parsed = urlsplit(base)
        wire_model = original.get("model", name)
        route = {"origin": parsed.scheme + "://" + parsed.netloc, "model": wire_model,
                 "backend": original.get("api_backend", endpoints.get("default_api_backend", "responses")),
                 "base_path": parsed.path, "credential_variables": sorted(set(variables))}
        route_key = route["backend"] + ":" + wire_model
        if route_key in routes and routes[route_key] != route:
            raise ValueError("ambiguous model/backend routes")
        routes[route_key] = route
    if not rows:
        raise ValueError("operator config has no model rows")
    config = {
        "disable_web_search": True, "disabled_mcp_servers": [], "model": rows,
        "endpoints": {"default_env_key": endpoints.get("default_env_key", defaults["default_env_key"])},
        "features": {"turn_summary": False, "remote_compaction_v2": True},
        "plugins": {"enabled": []}, "memory": {"enabled": False},
        "compat": {vendor: {key: False for key in ("agents", "hooks", "mcps", "rules", "sessions", "skills")}
                   for vendor in ("claude", "cursor")},
        "compaction": {"memory_flush": {"enabled": False}, "pruning": {"enabled": False}},
    }
    if baked_rows is None:
        config["models"] = {key: value for key, value in source.get("models", {}).items()
                            if key in ("default", "default_reasoning_effort", "web_search", "image_description", "session_summary")}
        config["models"]["allowed_models"] = list(rows)
        config["endpoints"]["models_base_url"] = original_base
    else:
        config["endpoints"].update(defaults["disabled_catalogue_endpoints"])
    return config, routes


def child_env(state):
    allowed = ("PATH", "LANG", "LC_ALL", "TERM", "TZ", "USER", "SHELL",
               "GROK_SHELL_BUNDLE_RG_PATH", "SDKROOT")
    env = {name: os.environ[name] for name in allowed if name in os.environ}
    names = {name for route in state["routes"].values() for name in route["credential_variables"]}
    env.update({name: os.environ[name] for name in names if name in os.environ})
    root = Path(state["temp_root"])
    env.update(HOME=str(root / "user-home"), GROK_HOME=str(root / "grok-home"),
               TMPDIR=str(root / "tmp"), CARGO_HOME=state["cargo_home"], RUSTUP_HOME=state["rustup_home"],
               GROK_AUTH_EXPIRED="1", GROK_AGENT_DASHBOARD="0",
               FLEET_CALL_LOG=str(Path(state["evidence"]) / "mcp-calls.jsonl"))
    if state.get("ca_path"):
        env.update(GROK_EXTRA_CA_BUNDLE=state["ca_path"], SSL_CERT_FILE=state["ca_path"])
    return env


def scrub_tree(root):
    redactor = Redactor()

    def fields(value):
        if isinstance(value, dict):
            return {key: fields(child) for key, child in value.items()
                    if key not in ("auth_header_prefix", "x_api_key_prefix", "auth_prefix")}
        if isinstance(value, list):
            return [fields(child) for child in value]
        return value

    for path in Path(root).rglob("*"):
        if path.is_symlink() or not path.is_file():
            continue
        data = path.read_bytes()
        if path.suffix in (".json", ".jsonl") and "native_history" not in path.parts and path.name != "pending_switch_projection":
            try:
                if path.suffix == ".json":
                    data = (json.dumps(fields(json.loads(data)), ensure_ascii=False, indent=2) + "\n").encode()
                else:
                    data = "".join(json.dumps(fields(json.loads(line)), ensure_ascii=False) + "\n"
                                   for line in data.decode().splitlines() if line.strip()).encode()
            except (ValueError, UnicodeError):
                pass
        private_write(path, redactor.scrub(data))


def sweep(roots, required_credentials):
    missing = [name for name in required_credentials if not os.environ.get(name)]
    if missing:
        raise ValueError("required credential(s) unset; literal sweep cannot certify absence: " + ", ".join(missing))
    required = [os.environ[name].encode() for name in required_credentials]
    values = sorted(set(credential_values() + required + [value.split(b"key=", 1)[-1] for value in required]), key=len, reverse=True)
    for root in roots:
        if not Path(root).is_dir():
            raise ValueError("sweep roots must be existing directories")
    fd, name = tempfile.mkstemp(prefix="verify-grok-patterns-")
    pattern = Path(name)
    hits = []
    checked = 0
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "wb") as stream:
            stream.write(b"\n".join(values) + b"\n")
        patterns = pattern.read_bytes().splitlines()
        for root in roots:
            for path in Path(root).rglob("*"):
                if path.is_symlink() or not path.is_file() or path == pattern:
                    continue
                data = path.read_bytes()
                checked += 1
                if SECRET_SHAPES.search(data) or any(value in data for value in patterns if value):
                    hits.append(str(path))
    finally:
        pattern.unlink()
    return {"files_checked": checked, "hit_files": hits, "pattern_file_mode": "0600", "pattern_file_removed": not pattern.exists()}
