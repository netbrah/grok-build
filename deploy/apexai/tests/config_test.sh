#!/usr/bin/env bash

set -euo pipefail

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

test_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd "$test_dir/../../.." && pwd)
config="$repo_root/deploy/apexai/managed_config.toml"
# The other APEX harness has its own moving MCP configuration. Compare with
# an explicit snapshot when requested; normal checks validate this artifact.
source_json=${APEXAI_APEX_SETTINGS:-}

[[ -f "$config" ]] || fail "managed config does not exist: $config"
[[ -z "$source_json" || -f "$source_json" ]] || fail "APEX settings snapshot does not exist: $source_json"

python_bin=${APEXAI_PYTHON:-}
if [[ -z "$python_bin" ]]; then
    if command -v python3.11 >/dev/null 2>&1; then
        python_bin=python3.11
    else
        python_bin=python3
    fi
fi

"$python_bin" - "$config" "$source_json" <<'PY'
import json
import re
import sys
import tomllib

config_path, source_path = sys.argv[1:]
with open(config_path, "rb") as fh:
    config = tomllib.load(fh)
source = None
if source_path:
    with open(source_path, encoding="utf-8") as fh:
        source = json.load(fh)

expected_names = {
    "asup", "brewbot", "cit", "clangd-rs", "confluence",
    "coretool", "coverage-rs", "fleet-skills", "ghe", "jira-ngage", "lore",
    "mastra-search", "ontap-cluster", "ontap-dev", "ontap-sdk",
    "presubmit-validate", "pyrefly", "reviewboard", "smartsolve",
}
actual = config.get("mcp_servers", {})
assert set(actual) == expected_names, (sorted(actual), sorted(expected_names))

def env_ref(value):
    if isinstance(value, str):
        match = re.fullmatch(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?", value)
        if match:
            return "${" + match.group(1) + "}"
    return value

for name, server in actual.items():
    assert bool(server.get("command")) != bool(server.get("url")), name
    assert server["startup_timeout_sec"] > 0, name
    assert server["tool_timeout_sec"] > 0, name
    assert "trust" not in server and "description" not in server, name

for name in sorted(expected_names if source else []):
    src = source["mcpServers"][name]
    got = actual[name]
    for field in ("command", "url"):
        if field in src:
            assert got.get(field) == env_ref(src[field]), (name, field, got.get(field), src[field])
        else:
            assert field not in got, (name, field)
    assert got.get("args", []) == [env_ref(v) for v in src.get("args", [])], name
    assert got.get("env", {}) == {k: env_ref(v) for k, v in src.get("env", {}).items()}, name
    assert got.get("headers", {}) == {k: env_ref(v) for k, v in src.get("headers", {}).items()}, name
    timeout = src["timeout"] // 1000
    assert src["timeout"] % 1000 == 0, name
    assert got.get("startup_timeout_sec") == timeout, name
    assert got.get("tool_timeout_sec") == timeout, name
    assert "trust" not in got and "description" not in got, name

if source:
    expected_disabled = {
        name: entry["excludeTools"]
        for name, entry in source["mcpServers"].items()
        if name in actual and entry.get("excludeTools")
    }
    assert config.get("disabled_mcp_tools", {}) == expected_disabled

# Fleet endpoints, credentials, default model and model rows are baked into
# the apex-deploy binary, rather than pinned by this MCP/skills overlay.
assert not config.get("model") and not config.get("models")
assert config["skills"]["paths"] == ["/x/eng/apex/apexai/bundled", "~/.apex/skills"]
assert config["paths"]["extra_rule_dirs"] == ["/x/eng/apex/apexai/rules"]
assert config["hints"] == {
    "new_session_worktree_mode": "never",
    "fork_worktree_mode": "never",
}
# Preserve the existing live fleet policy while disabling ActiveIQ.
assert config["features"] == {
    "remote_fetch": False,
    "web_fetch": False,
    "image_gen": False,
    "video_gen": False,
    "remote_compaction_v2": True,
    "multi_agent_v2": True,
    "lsp_tools": True,
}
assert config["compat"] == {
    "claude": {
        "web_fetch_permissions": False,
        "web_search_permissions": False,
    },
}
assert config["subagents"]["toggle"] == {"explore": False}
assert config["disabled_mcp_servers"] == [
    "jira_oss", "confluence_oss", "github_onprem", "opengrok-search",
    "code-coverage", "brmaker", "clangd", "ontap-dev-tools", "mcp-vsim",
    "cognee", "cognee-rs",
]
assert config["skills"]["disabled"] == ["cognee-memory", "remember-recall"]
assert config["skills"]["ignore"] == [
    "/x/eng/apex/apexai/bundled/cognee-memory",
    "~/.apex/skills/remember-recall",
    "~/.apex/extensions/cognee/skills",
]
assert actual["ghe"]["env"]["GHE_MCP_REPO_SLUG"] == "streamline/DOT"

credential_name = re.compile(r"TOKEN|KEY|SECRET|PASSWORD|AUTH|COOKIE", re.I)
allowed_literal_paths = {"AIQ_TOKEN_COMMAND", "SMARTSOLVE_COOKIE_PATH"}
for name, server in actual.items():
    for section in ("env", "headers"):
        for key, value in server.get(section, {}).items():
            if credential_name.search(key) and key not in allowed_literal_paths:
                assert isinstance(value, str) and value.startswith("${"), (name, key)

print("structured config contract: 19 MCPs, ActiveIQ disabled, timeouts and credential references")
PY

tmp_root=$(mktemp -d "${TMPDIR:-/tmp}/apexai-config-test.XXXXXX")
trap 'rm -rf "$tmp_root"' EXIT
mkdir -p "$tmp_root/home/.apexai"

original_cargo_home=${CARGO_HOME:-$HOME/.cargo}
original_rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
export HOME="$tmp_root/home"
export CARGO_HOME=$original_cargo_home
export RUSTUP_HOME=$original_rustup_home
export GROK_HOME="$HOME/.apexai"
export GROK_MANAGED_CONFIG_PATH="$config"
export APEX_LLM_PROXY_KEY=dummy
export AIQ_ACCESS_TOKEN=dummy
export BREWBOT_API_KEY=dummy
export CONFLUENCE_TOKEN=dummy
export CONFLUENCE_USERNAME=engineer@redacted.invalid.com
export GHE_TOKEN=dummy
export JENKINS_STREAMLINE_TOKEN=dummy
export JENKINS_STREAMLINE_USER=engineer
export JIRA_TOKEN=dummy
export MASTRA_CREDENTIAL='Bearer dummy'
export REVIEWBOARD_API_TOKEN=dummy
export CIT_MCP_BIN=/bin/true
export CONFLUENCE_MCP_BIN=/bin/true
export CORETOOL_BIN=/bin/true
export COVERAGE_BIN=/bin/true
export GHE_MCP_BIN=/bin/true
export JIRA_NGAGE_MCP_BIN=/bin/true
export ONTAP_DEV_BIN=/bin/true
export PRESUBMIT_VALIDATE_MCP_BIN=/bin/true
export REVIEWBOARD_MCP_BIN=/bin/true
export SMARTSOLVE_FLEET_BIN=/bin/true
export LORE_HTTP_URL=http://127.0.0.1:2/mcp
export MASTRA_HTTP_URL=http://127.0.0.1:3/mcp
export APEX_FLEET_COGNEE_MCP_URL=http://127.0.0.1:4/mcp
export CLANGD_MCP_URL=http://127.0.0.1:5/mcp
export PYREFLY_MCP_URL=http://127.0.0.1:1/mcp

inspect_json="$tmp_root/inspect.json"
test_binary=${APEXAI_TEST_BIN:-/x/eng/apex/apexai/bin/apexai}
[[ -x "$test_binary" ]] || fail "runtime binary not found: $test_binary (set APEXAI_TEST_BIN to a built harness)"
"$test_binary" inspect --json > "$inspect_json"

jq -e '.mcpServers | length == 19' "$inspect_json" >/dev/null || fail 'runtime did not load 19 MCP servers'
jq -e 'all(.mcpServers[]; .name != "activeiq")' "$inspect_json" >/dev/null || fail 'runtime still registered ActiveIQ'
jq -e '.mcpConfigProblems // [] | length == 0' "$inspect_json" >/dev/null || fail 'runtime reported invalid MCP configuration'
jq -e --arg path "$config" '.configSources.layers[] | select(.role == "managed-path" and .path == $path)' "$inspect_json" >/dev/null \
    || fail 'inspect did not report the launcher-selected managed config'

# Legacy user definitions remain on disk but must never reach MCP startup.
cat > "$GROK_HOME/config.toml" <<'EOF'
[mcp_servers.cognee]
url = "http://127.0.0.1:1/mcp"
[mcp_servers.cognee-rs]
url = "http://127.0.0.1:2/mcp"
EOF
for server in cognee cognee-rs; do
    if "$test_binary" mcp doctor "$server" --json > "$tmp_root/$server.json"; then
        fail "$server was not disabled by managed config"
    fi
    jq -e '.servers | length == 1 and all(.[]; .checks | length == 1 and all(.[]; .label == "disabled in config" and .passed == false))' \
        "$tmp_root/$server.json" >/dev/null || fail "$server attempted startup instead of stopping at the disable check"
done
mkdir -p "$GROK_HOME/skills/remember-recall"
cat > "$GROK_HOME/skills/remember-recall/SKILL.md" <<'EOF'
---
name: remember-recall
description: Fixture manual memory skill
---
Fixture
EOF
"$test_binary" inspect --json > "$inspect_json"
jq -e 'all(.skills[]; if .name == "cognee-memory" or .name == "remember-recall" then .disabled == true else true end)' \
    "$inspect_json" >/dev/null || fail 'manual Cognee memory skill remained active'

printf 'PASS: ApexAI managed config parity, passive Cognee policy, and runtime parsing\n'
