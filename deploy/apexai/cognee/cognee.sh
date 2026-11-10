# shellcheck shell=bash
# Cognee session memory for apexai, sourced by apexai.sh.
#
# Port of the APEX launcher's _apex_cognee_hydrate. The release (server binary,
# hook scripts) is the same immutable NFS artifact the gemini-format
# extension uses, and the runtime root is the same host-local directory, so APEX
# and apexai share one server and one memory store per host user. The release's
# remote fleet mirror is disabled for apexai sessions. Hook scripts
# reach the server through the environment exported here; grok-hook.py adapts
# grok hook payloads to the release scripts.
#
# On by default; APEXAI_COGNEE=0 disables it for a launch. Every failure leaves
# memory disabled and returns 0: the launcher never aborts because of Cognee.

_apx_cognee_link() {
    # Point $2 at $1. A user's own file or link is never replaced; only a link that
    # already points into the managed Cognee tree is retargeted.
    local target=$1 link=$2 managed=$3 current tmp
    if [[ -L "$link" ]]; then
        current=$(readlink -- "$link") || return 0
        [[ "$current" == "$target" ]] && return 0
        case "$current" in
            "$managed"/*) ;;
            *) return 0 ;;
        esac
        tmp="$link.apexai.$$"
        if ln -sfn -- "$target" "$tmp" 2>/dev/null && mv -fT -- "$tmp" "$link" 2>/dev/null; then
            return 0
        fi
        rm -f -- "$tmp" 2>/dev/null
        return 0
    fi
    [[ -e "$link" ]] && return 0
    ln -sT -- "$target" "$link" 2>/dev/null
    return 0
}

_apx_cognee_hydrate() {
    unset APEXAI_COGNEE_ACTIVE APEXAI_COGNEE_RELEASE_DIR APEXAI_COGNEE_HOOK COGNEE_BASE_URL COGNEE_API_KEY
    [[ "${APEXAI_COGNEE:-1}" == 0 ]] && return 0
    if ! command -v python3 >/dev/null 2>&1 || ! command -v timeout >/dev/null 2>&1; then
        printf 'apexai: bounded Cognee bootstrap is unavailable; memory disabled\n' >&2
        return 0
    fi

    local ext_root="${APEX_COGNEE_EXTENSION_ROOT:-/x/eng/apex/fleet/extensions/cognee}"
    local releases_root release runtime_root key_file ready_file expected_sha service_url api_key
    releases_root=$(readlink -f "$ext_root/releases" 2>/dev/null || true)
    release=$(readlink -f "${APEX_COGNEE_RELEASE:-$ext_root/current}" 2>/dev/null || true)
    if [[ -z "$releases_root" || -z "$release" ]]; then
        printf 'apexai: Cognee release is unavailable; memory disabled\n' >&2
        return 0
    fi
    case "$release" in
        "$releases_root"/*) ;;
        *)
            printf 'apexai: refusing Cognee release outside managed releases; memory disabled\n' >&2
            return 0
            ;;
    esac
    if [[ ! -x "$release/bin/cognee-http-server" \
          || ! -r "$release/bin/SHA256SUMS" \
          || ! -r "$release/scripts/ensure-managed-server.py" ]]; then
        printf 'apexai: Cognee release has no managed HTTP server; memory disabled\n' >&2
        return 0
    fi
    expected_sha=$(awk '$2 == "cognee-http-server" || $2 == "bin/cognee-http-server" { print $1; exit }' "$release/bin/SHA256SUMS" 2>/dev/null || true)
    if [[ ! "$expected_sha" =~ ^[[:xdigit:]]{64}$ ]]; then
        printf 'apexai: Cognee release has no valid server digest; memory disabled\n' >&2
        return 0
    fi

    runtime_root="${APEX_COGNEE_LOCAL_ROOT:-/var/tmp/apex-cognee-${UID}}"
    local parent="$runtime_root"
    if [[ "$runtime_root" != /var/tmp/* ]]; then
        printf 'apexai: Cognee state must be host-local; memory disabled\n' >&2
        return 0
    fi
    while [[ -n "$parent" && "$parent" != / ]]; do
        if [[ -L "$parent" ]]; then
            printf 'apexai: unsafe host-local Cognee path; memory disabled\n' >&2
            return 0
        fi
        parent=${parent%/*}
    done
    runtime_root=$(readlink -m -- "$runtime_root" 2>/dev/null) || return 0
    if [[ "$runtime_root" != /var/tmp/* ]]; then
        printf 'apexai: Cognee state must be host-local; memory disabled\n' >&2
        return 0
    fi
    key_file="$runtime_root/http-api.key"
    ready_file="$runtime_root/ready.json"

    # Same values as the APEX launcher. The first launcher to start the shared
    # server fixes its environment, so these must stay in step with it.
    export APEX_COGNEE_DATASET="${APEX_COGNEE_DATASET:-agent_sessions}"
    export APEX_COGNEE_IMPROVE_EVERY="${APEX_COGNEE_IMPROVE_EVERY:-10}"
    # Hooks only; the server does not read it. apexai stores Q&A for
    # in-session recall and never builds the graph (no LLM spend per turn).
    export COGNEE_AUTO_IMPROVE_EVERY=0
    export APEX_COGNEE_BIN="$release/bin/cognee-http-server"
    export APEX_COGNEE_ROOT="$runtime_root"
    export COGNEE_PLUGIN_STATE_DIR="$runtime_root/plugin-state"
    export COGNEE_PLUGIN_SHARED_ROOT="$runtime_root/plugin-runtime"
    export DATA_ROOT_DIRECTORY="$runtime_root/data"
    export SYSTEM_ROOT_DIRECTORY="$runtime_root/system"
    export CACHE_ROOT_DIRECTORY="$runtime_root/cache"
    export RELATIONAL_DB_URL="sqlite://$runtime_root/system/cognee.db"
    export GRAPH_DATABASE_PROVIDER="ladybug"
    export GRAPH_FILE_PATH="$runtime_root/system/graph"
    export VECTOR_DB_PROVIDER="lancedb"
    export VECTOR_DB_URL="$runtime_root/system/vectors"
    export COGNEE_SESSION_STORE="seaorm"
    export COGNEE_SESSION_DIR="$runtime_root/system/sessions"
    export LLM_PROVIDER="${APEX_COGNEE_LLM_PROVIDER:-openai}"
    export LLM_ENDPOINT="${APEX_COGNEE_LLM_ENDPOINT:-https://llm-proxy-api.ai.eng.redacted.invalid.com}"
    export LLM_MODEL="${APEX_COGNEE_LLM_MODEL:-gpt-5.6-luna}"
    export LLM_API_KEY="${APEX_LLM_PROXY_KEY:-}"
    export EMBEDDING_PROVIDER="${APEX_COGNEE_EMBEDDING_PROVIDER:-openai}"
    export EMBEDDING_ENDPOINT="${APEX_COGNEE_EMBEDDING_ENDPOINT:-https://llm-proxy-api.ai.eng.redacted.invalid.com}"
    export EMBEDDING_MODEL_NAME="${APEX_COGNEE_EMBEDDING_MODEL:-text-embedding-3-large}"
    export EMBEDDING_DIMENSIONS="${APEX_COGNEE_EMBEDDING_DIMENSIONS:-3072}"
    export EMBEDDING_API_KEY="${APEX_LLM_PROXY_KEY:-}"
    export DEFAULT_USER_EMAIL="${USER:-unknown}@redacted.invalid.com"
    export COGNEE_RESPONSES_CLIENT_ENABLED="false"
    export COGNEE_MANAGED_ENDPOINT="1"
    export COGNEE_CODE_AUTOINDEX="off"
    export COGNEE_HTTP_API_KEY_FILE="$key_file"
    export COGNEE_HTTP_READY_FILE="$ready_file"
    export COGNEE_SESSION_PREFIX="${COGNEE_SESSION_PREFIX:-apexai}"
    # No remote fleet mirror: the release drainer makes no network call without a key.
    export COGNEE_FLEET_API_KEY_FILE=/dev/null
    unset COGNEE_BASE_URL COGNEE_API_KEY COGNEE_FLEET_API_KEY

    if ! service_url=$(timeout --kill-after=1s 10s python3 "$release/scripts/ensure-managed-server.py" \
        --binary "$APEX_COGNEE_BIN" \
        --runtime-dir "$runtime_root" \
        --expected-sha256 "$expected_sha" \
        --timeout 8 2>/dev/null); then
        printf 'apexai: Cognee managed server unavailable; memory disabled\n' >&2
        return 0
    fi
    if [[ ! "$service_url" =~ ^http://127\.0\.0\.1:([0-9]{1,5})$ ]] \
        || (( 10#${BASH_REMATCH[1]:-0} < 1 || 10#${BASH_REMATCH[1]:-0} > 65535 )); then
        printf 'apexai: invalid Cognee readiness endpoint; memory disabled\n' >&2
        return 0
    fi
    local key_metadata
    key_metadata=$(stat -c '%u:%a:%h' -- "$key_file" 2>/dev/null) || return 0
    if [[ -L "$key_file" || ! -f "$key_file" \
        || ( "$key_metadata" != "$UID:600:1" && "$key_metadata" != "$UID:400:1" ) ]] \
        || ! IFS= read -r api_key < "$key_file"; then
        printf 'apexai: unsafe Cognee API key file; memory disabled\n' >&2
        return 0
    fi
    api_key=${api_key%$'\r'}
    if [[ ! "$api_key" =~ ^[[:graph:]]{32,4096}$ ]]; then
        printf 'apexai: invalid Cognee API key file; memory disabled\n' >&2
        return 0
    fi
    export COGNEE_API_KEY=$api_key
    export COGNEE_BASE_URL=$service_url
    export APEXAI_COGNEE_RELEASE_DIR=$release
    export APEXAI_COGNEE_HOOK="$_apx_root/cognee/grok-hook.py"
    export APEXAI_COGNEE_ACTIVE=1

    # Hooks are inert unless APEXAI_COGNEE_ACTIVE=1, so the link can stay in place
    # across launches with memory disabled.
    if install -d -m 700 "$GROK_HOME/hooks" 2>/dev/null; then
        _apx_cognee_link "$_apx_root/cognee/hooks.json" "$GROK_HOME/hooks/cognee.json" "$_apx_root/cognee"
    fi
    return 0
}
