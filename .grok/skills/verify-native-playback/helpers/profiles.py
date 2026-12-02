import copy
import os
from pathlib import Path
import re
import shlex

from common import digest, read_json

PROFILE_ROOT = Path(__file__).resolve().parents[1] / "profiles"
PATH_EXPORTS = {
    "binary": "VERIFY_BINARY", "config": "VERIFY_CONFIG", "ca": "VERIFY_CA_BUNDLE",
    "code_worktree": "VERIFY_CODE_WORKTREE", "redteam_root": "VERIFY_REDTEAM_ROOT",
    "evidence_root": "VERIFY_EVIDENCE_ROOT", "temp_parent": "VERIFY_TEMP_PARENT",
}
ROLE_EXPORTS = {
    "smoke": "SMOKE_MODEL", "openai": "OPENAI_MODEL", "anthropic": "ANTHROPIC_MODEL",
    "messages_search": "MESSAGES_SEARCH_MODEL", "responses_search": "RESPONSES_SEARCH_MODEL",
    "gemini": "GEMINI_MODEL", "switch_from": "SWITCH_FROM_MODEL", "switch_to": "SWITCH_TO_MODEL",
    "baked_windows": "BAKED_WINDOW_MODEL",
}


def load_profile(selected):
    path = Path(selected).expanduser()
    if path.is_dir():
        path = path / "profile.json"
    elif not path.is_file():
        path = PROFILE_ROOT / selected / "profile.json"
    path = path.resolve(strict=True)
    profile = read_json(path)
    if profile.get("schema_version") != 1 or profile.get("kind") not in ("proxy", "first-party"):
        raise ValueError("unsupported environment profile")
    if profile.get("seed_mode") not in ("operator", "profile"):
        raise ValueError("unsupported profile seed mode")
    credentials = profile.get("required_credentials", [])
    if not credentials or not all(re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name) for name in credentials):
        raise ValueError("profile credentials must name environment variables")
    profile = copy.deepcopy(profile)
    unresolved = []
    for name, value in profile["paths"].items():
        if value is None:
            continue
        expanded = os.path.expandvars(os.path.expanduser(value))
        if re.search(r"\$\{?[A-Za-z_]", expanded):
            profile["paths"][name] = None
            unresolved.append(name)
        else:
            profile["paths"][name] = str(Path(expanded).resolve())
    profile["unresolved_paths"] = unresolved
    profile["file"] = str(path)
    profile["file_sha256"] = digest(path)
    return profile


def shell_variables(profile):
    variables = {variable: profile["paths"].get(name) or "" for name, variable in PATH_EXPORTS.items()}
    variables.update({variable: profile["roles"].get(name) or "" for name, variable in ROLE_EXPORTS.items()})
    variables["VERIFY_PROFILE_KIND"] = profile["kind"]
    variables["VERIFY_PROFILE_STATUS"] = profile["status"]
    return "\n".join(f"export {name}={shlex.quote(value)}" for name, value in variables.items())


def profile_source(profile, operator_source):
    if profile["seed_mode"] == "operator":
        source = copy.deepcopy(operator_source)
        for name, overrides in profile.get("row_overrides", {}).items():
            if name not in source.get("model", {}):
                raise ValueError("profile override row is missing: " + name)
            source["model"][name].update(copy.deepcopy(overrides))
        return source
    return {
        "model": copy.deepcopy(profile["rows"]),
        "models": {"default": profile["roles"]["smoke"]},
        "endpoints": {"models_base_url": profile["catalogue_base_url"], "default_env_key": profile["default_env_key"]},
    }


def profile_defaults(profile):
    return {key: profile[key] for key in ("catalogue_base_url", "default_env_key", "disabled_catalogue_endpoints")}


def role_model(state, role, explicit=None):
    model = explicit or state["environment"]["roles"].get(role)
    if not model:
        raise ValueError(f"the selected profile has no {role} model; adapt the profile or choose a supported variant")
    return model


def post_budget(state, requested, category):
    budgets = state["environment"]["budgets"]
    value = requested if requested is not None else budgets[category]
    if not 0 < value <= budgets["maximum_posts"]:
        raise ValueError("requested POST budget exceeds the environment profile limit")
    return value


def require_live_profile(state):
    if state["environment"]["status"] != "VERIFIED-LIVE" and not state.get("allow_unverified"):
        raise ValueError("UNVERIFIED-ON-THIS-MACHINE: adapt paths/pathspecs and explicitly acknowledge --allow-unverified before live use")
