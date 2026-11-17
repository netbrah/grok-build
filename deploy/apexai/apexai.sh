#!/usr/bin/env bash

set -euo pipefail

# Credential material must never be exposed when a caller has shell tracing on.
[[ $- == *x* ]] && set +x

_apx_self=${BASH_SOURCE[0]}
while [[ -L "$_apx_self" ]]; do
    _apx_dir=$(cd "$(dirname "$_apx_self")" && pwd)
    _apx_link=$(readlink "$_apx_self")
    case "$_apx_link" in
        /*) _apx_self=$_apx_link ;;
        *) _apx_self=$_apx_dir/$_apx_link ;;
    esac
done
_apx_root=$(cd "$(dirname "$_apx_self")" && pwd)
_apx_shared_apex_root=${APEXAI_SHARED_APEX_ROOT:-/u/redacted.invalid/tools/apex}
export GROK_HOME="$HOME/.apexai"
mkdir -p "$GROK_HOME"

if [[ -f "$HOME/.bashrc" && -r "$HOME/.bashrc" ]]; then
    _apx_credential_names=(
        APEX_LLM_PROXY_KEY GITHUB_TOKEN GHE_TOKEN JIRA_TOKEN
        CONFLUENCE_TOKEN CONFLUENCE_USERNAME REVIEWBOARD_API_TOKEN
        MASTRA_TOKEN JENKINS_SL03_TOKEN JENKINS_STREAMLINE_USER JENKINS_STREAMLINE_TOKEN
        LOGSCALE_API_TOKEN
    )
    for _apx_name in "${_apx_credential_names[@]}"; do
        [[ -n "${!_apx_name:-}" ]] && continue
        _apx_export=$(grep -E "^[[:space:]]*(export[[:space:]]+)?${_apx_name}=" "$HOME/.bashrc" 2>/dev/null | tail -1 || true)
        if [[ -n "$_apx_export" ]]; then
            eval "$_apx_export"
            export "${_apx_name?}"
        fi
    done
    unset _apx_credential_names _apx_name _apx_export
fi

_apx_apex_launcher=$_apx_shared_apex_root/apex
if [[ ! -r "$_apx_apex_launcher" ]]; then
    printf 'apexai: APEX OPSEC decoder is unavailable at %s\n' "$_apx_apex_launcher" >&2
    exit 1
fi

# Source only APEX's side-effect-free decoder/function prelude.
export APEX_FAILOVER_COPILOT=false
export APEX_OPSEC_TEST_MODE=1
# shellcheck source=/dev/null
source "$_apx_apex_launcher"
unset APEX_OPSEC_TEST_MODE

if ! declare -F _opsec_mcp_env_decode >/dev/null 2>&1; then
    printf 'apexai: APEX OPSEC decoder function was not loaded\n' >&2
    exit 1
fi

_apx_blob=$_apx_shared_apex_root/opsec/bin/.apex-mcp-env.dat
_apx_decoded=$(_opsec_mcp_env_decode "$_apx_blob" 2>/dev/null) || _apx_decoded=
if [[ -n "$_apx_decoded" ]] && grep -q '^[[:space:]]*export[[:space:]]' <<<"$_apx_decoded"; then
    eval "$_apx_decoded" 2>/dev/null || true
fi
unset _apx_decoded

_apx_key_hash() {
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s' "$1" | sha256sum | cut -c1-16
    elif command -v shasum >/dev/null 2>&1; then
        printf '%s' "$1" | shasum -a 256 | cut -c1-16
    else
        return 1
    fi
}

# Detect a stale inherited proxy key, refresh it from ~/.bashrc, and cache a
# successful validation for one hour. This is adapted from the fleet APEX
# launcher; failures warn but remain the model client's final authority.
_apx_key_selfheal() {
    [[ -n "${APEXAI_SKIP_KEY_VALIDATE:-${APEX_SKIP_KEY_VALIDATE:-}}" ]] && return 0
    [[ -z "${APEX_LLM_PROXY_KEY:-}" ]] && return 0
    command -v curl >/dev/null 2>&1 || return 0

    local sentinel="$GROK_HOME/.llm-key-validated"
    local now current_hash cached_ts cached_hash age
    now=$(date +%s)
    current_hash=$(_apx_key_hash "$APEX_LLM_PROXY_KEY" 2>/dev/null) || return 0
    if [[ -f "$sentinel" ]]; then
        cached_ts=
        cached_hash=
        IFS=' ' read -r cached_ts cached_hash < "$sentinel" 2>/dev/null || true
        if [[ "$cached_hash" == "$current_hash" && "$cached_ts" =~ ^[0-9]+$ ]]; then
            age=$((now - cached_ts))
            [[ $age -lt 3600 ]] && return 0
        fi
    fi

    local code
    local probe_body='{"model":"gpt-3.5-turbo","max_tokens":1,"messages":[{"role":"user","content":"."}]}'
    local probe_ua='Apex/apexai-launcher-precheck'
    code=$(curl -s --max-time 5 -o /dev/null -w '%{http_code}' \
        -H "User-Agent: $probe_ua" \
        -H "Authorization: Bearer $APEX_LLM_PROXY_KEY" \
        -H 'Content-Type: application/json' \
        -X POST 'https://llm-proxy-api.ai.eng.redacted.invalid.com/v1/chat/completions' \
        -d "$probe_body" 2>/dev/null) || code=000

    if [[ "$code" != 403 && -n "$code" && "$code" != 000 ]]; then
        printf '%s %s\n' "$now" "$current_hash" > "$sentinel"
        return 0
    fi

    local fresh_line fresh
    fresh_line=
    if [[ -f "$HOME/.bashrc" && -r "$HOME/.bashrc" ]]; then
        fresh_line=$(grep -E '^[[:space:]]*export[[:space:]]+APEX_LLM_PROXY_KEY=' "$HOME/.bashrc" 2>/dev/null | tail -1 || true)
    fi
    fresh=
    if [[ -n "$fresh_line" ]]; then
        fresh=$(
            unset APEX_LLM_PROXY_KEY
            eval "$fresh_line"
            printf '%s' "${APEX_LLM_PROXY_KEY:-}"
        )
    fi
    if [[ -n "$fresh" && "$fresh" != "$APEX_LLM_PROXY_KEY" ]]; then
        export APEX_LLM_PROXY_KEY=$fresh
        code=$(curl -s --max-time 5 -o /dev/null -w '%{http_code}' \
            -H "User-Agent: $probe_ua" \
            -H "Authorization: Bearer $APEX_LLM_PROXY_KEY" \
            -H 'Content-Type: application/json' \
            -X POST 'https://llm-proxy-api.ai.eng.redacted.invalid.com/v1/chat/completions' \
            -d "$probe_body" 2>/dev/null) || code=000
        if [[ "$code" != 403 && -n "$code" && "$code" != 000 ]]; then
            current_hash=$(_apx_key_hash "$APEX_LLM_PROXY_KEY" 2>/dev/null) || return 0
            if [[ -n "${TMUX:-}" ]] && command -v tmux >/dev/null 2>&1; then
                tmux setenv -g APEX_LLM_PROXY_KEY "$APEX_LLM_PROXY_KEY" 2>/dev/null || true
            fi
            printf '%s %s\n' "$now" "$current_hash" > "$sentinel"
            printf '\033[33m[apexai] refreshed stale APEX_LLM_PROXY_KEY from ~/.bashrc\033[0m\n' >&2
            return 0
        fi
    fi

    printf '\033[31m[apexai] APEX_LLM_PROXY_KEY rejected by proxy (HTTP %s) and ~/.bashrc did not provide a valid replacement.\033[0m\n' "$code" >&2
    printf '\033[31m         Mint a new key: https://llm-proxy-web.ai.eng.redacted.invalid.com/Manage_keys\033[0m\n' >&2
}
_apx_key_selfheal
unset -f _apx_key_selfheal _apx_key_hash

if [[ -z "${APEX_LLM_PROXY_KEY:-}" ]]; then
    printf 'apexai: APEX_LLM_PROXY_KEY is missing; export it from ~/.bashrc\n' >&2
    exit 1
fi

export MASTRA_SSO="$APEX_LLM_PROXY_KEY"
export MASTRA_CREDENTIAL="${MASTRA_TOKEN:-Bearer ${MASTRA_SSO}}"

_apx_prepare_confluence_username() {
    [[ -n "${CONFLUENCE_USERNAME:-}" ]] && {
        export CONFLUENCE_USERNAME
        return 0
    }

    local login display first last
    local -a parts
    login=$(id -un 2>/dev/null || whoami 2>/dev/null || true)
    display=
    first=
    last=
    parts=()
    if [[ -n "$login" ]] && command -v getent >/dev/null 2>&1; then
        display=$(getent passwd "$login" 2>/dev/null | awk -F: 'NR == 1 { split($5, p, ","); print p[1] }' || true)
        read -r -a parts <<<"$display"
        if (( ${#parts[@]} >= 2 )); then
            first=$(printf '%s' "${parts[0]}" | tr '[:upper:]' '[:lower:]' | tr -cd '[:alnum:]._-')
            last=$(printf '%s' "${parts[${#parts[@]}-1]}" | tr '[:upper:]' '[:lower:]' | tr -cd '[:alnum:]._-')
        fi
    fi
    if [[ -n "$first" && -n "$last" ]]; then
        export CONFLUENCE_USERNAME="${first}.${last}@redacted.invalid.com"
    elif [[ -n "$login" ]]; then
        export CONFLUENCE_USERNAME="${login}@redacted.invalid.com"
    fi
}
_apx_prepare_confluence_username
unset -f _apx_prepare_confluence_username

#_apx_aiq_refresh=$_apx_shared_apex_root/apex-cse/refresh-aiq-token.sh
#if [[ -x "$_apx_aiq_refresh" ]]; then
#    _apx_aiq_token=$(bash "$_apx_aiq_refresh" 2>/dev/null) || _apx_aiq_token=
#    if [[ -n "$_apx_aiq_token" ]]; then
#        export AIQ_ACCESS_TOKEN=$_apx_aiq_token
#    fi
#    unset _apx_aiq_token
#fi

export GH_HOST=github.eng.redacted.invalid.com
if [[ -n "${GHE_TOKEN:-}" ]]; then
    export GH_ENTERPRISE_TOKEN=$GHE_TOKEN
fi

_apx_ca=
for _apx_candidate in \
    "$_apx_shared_apex_root/ca-bundle.pem" \
    /etc/pki/tls/certs/ca-bundle.crt \
    /etc/ssl/certs/ca-certificates.crt \
    /etc/ssl/cert.pem; do
    if [[ -f "$_apx_candidate" ]]; then
        _apx_ca=$_apx_candidate
        break
    fi
done
if [[ -n "$_apx_ca" ]]; then
    export NODE_EXTRA_CA_CERTS="${NODE_EXTRA_CA_CERTS:-$_apx_ca}"
    export SSL_CERT_FILE=$_apx_ca
    export REQUESTS_CA_BUNDLE=$_apx_ca
    export CURL_CA_BUNDLE=$_apx_ca
fi

_apx_proxy=${APEXAI_CORP_PROXY:-http://svc-proxy.cls.eng.redacted.invalid.com:3128/}
export HTTPS_PROXY=$_apx_proxy
export https_proxy=$_apx_proxy
export HTTP_PROXY=$_apx_proxy
export http_proxy=$_apx_proxy
export NO_GRPC_PROXY='*'
_apx_no_proxy='.eng.redacted.invalid.com,.englab.redacted.invalid.com,localhost,127.0.0.1'
if [[ -n "${NO_PROXY:-}" ]]; then
    _apx_no_proxy="$NO_PROXY,$_apx_no_proxy"
fi
export NO_PROXY=$_apx_no_proxy
export no_proxy=$_apx_no_proxy

export GROK_MANAGED_CONFIG_PATH="$_apx_root/managed_config.toml"
# The apex-deploy binary supplies the proxy endpoint, APEX credential default,
# and fleet User-Agent. Preserve explicit environment overrides from the user.

_apx_binary=$_apx_root/bin/apexai
if [[ ! -r "$GROK_MANAGED_CONFIG_PATH" ]]; then
    printf 'apexai: managed config is unavailable at %s\n' "$GROK_MANAGED_CONFIG_PATH" >&2
    exit 1
fi
if [[ ! -x "$_apx_binary" ]]; then
    printf 'apexai: fleet binary is unavailable at %s\n' "$_apx_binary" >&2
    exit 1
fi

# The compatibility helper is installed beside this launcher and is shared with
# install.sh so simultaneous launches and reinstalls use the same home lock.
if [[ ! -r "$_apx_root/home-compat.sh" ]]; then
    printf 'apexai: home compatibility helper is unavailable at %s\n' "$_apx_root/home-compat.sh" >&2
    exit 1
fi
# shellcheck source=deploy/apexai/home-compat.sh
source "$_apx_root/home-compat.sh"
_apx_prepare_home_compat "$GROK_HOME" "$_apx_root/apexai.sh"
unset -f _apx_prepare_home_compat _apx_bashrc_block

# Link the fleet language-server definitions to $GROK_HOME/lsp.json. A user's own file or link
# is never replaced; only a dangling link into this install is repaired. Each step is a single
# atomic filesystem operation, so concurrent launches need no lock.
_apx_prepare_lsp_link() {
    local fleet="$_apx_root/lsp/lsp.json" link="$GROK_HOME/lsp.json" current tmp

    [[ -r "$fleet" ]] || return 0
    if [[ -L "$link" ]]; then
        current=$(readlink -- "$link") || return 0
        [[ "$current" == "$fleet" ]] && return 0
        [[ -e "$link" || "$current" != "$_apx_root"/* ]] && return 0
        tmp="$link.apexai.$$"
        if ln -sfn -- "$fleet" "$tmp" 2>/dev/null && mv -fT -- "$tmp" "$link" 2>/dev/null; then
            return 0
        fi
        rm -f -- "$tmp" 2>/dev/null
        return 0
    fi
    [[ -e "$link" ]] && return 0
    ln -sT -- "$fleet" "$link" 2>/dev/null
    return 0
}
_apx_prepare_lsp_link || true
unset -f _apx_prepare_lsp_link

# Optional bootstraps run with a deadline and return only explicitly allowed exports.
_apx_optional_hydrate() {
    local component=$1 function=$2 deadline=$3 library name index value='' count=0 expected
    shift 3
    local -a names=("$@") values=()
    library="$_apx_root/$component/$component.sh"
    [[ -r "$library" ]] && command -v timeout >/dev/null 2>&1 || return 0
    [[ -n "${names[0]-}" ]] || return 0
    expected=$((2 * ${#names[@]} + 2))
    # read -d is supported by Bash 4.2; mapfile -d requires Bash 4.4.
    while IFS= read -r -d '' value; do
        values[count]=$value
        (( count += 1 ))
        (( count <= expected )) || return 0
    done < <(
        timeout --kill-after=0.5s "${deadline}s" bash -c '
            set +x
            set -u
            umask 077
            _apx_root=$1
            library=$2
            function=$3
            shift 3
            {
                source "$library" || exit 1
                declare -F "$function" >/dev/null || exit 1
                "$function" || exit 1
            } >/dev/null 2>&1
            printf "%s\0" apexai-bootstrap-v1
            for name; do
                printf "%s\0%s\0" "$name" "${!name-}"
            done
            printf "%s\0" complete
        ' bootstrap "$_apx_root" "$library" "$function" "${names[@]}" 2>/dev/null
    )
    [[ -z "$value" ]] || return 0
    (( count == expected )) || return 0
    [[ "${values[0]}" == apexai-bootstrap-v1 && "${values[count - 1]}" == complete ]] || return 0
    for index in "${!names[@]}"; do
        [[ "${values[2 * index + 1]}" == "${names[index]}" ]] || return 0
    done
    for index in "${!names[@]}"; do
        name=${names[index]}
        export "$name=${values[2 * index + 2]}"
    done
} 2>/dev/null

# Cognee is passive session memory only; stale inherited activation is never reused.
unset APEXAI_COGNEE_ACTIVE APEXAI_COGNEE_RELEASE_DIR APEXAI_COGNEE_HOOK COGNEE_BASE_URL COGNEE_API_KEY COGNEE_FLEET_API_KEY
_apx_optional_hydrate cognee _apx_cognee_hydrate 12 \
    APEXAI_COGNEE_ACTIVE APEXAI_COGNEE_RELEASE_DIR APEXAI_COGNEE_HOOK COGNEE_BASE_URL COGNEE_API_KEY \
    APEX_COGNEE_DATASET APEX_COGNEE_IMPROVE_EVERY APEX_COGNEE_BIN APEX_COGNEE_ROOT \
    COGNEE_AUTO_IMPROVE_EVERY COGNEE_PLUGIN_STATE_DIR COGNEE_PLUGIN_SHARED_ROOT \
    DATA_ROOT_DIRECTORY SYSTEM_ROOT_DIRECTORY CACHE_ROOT_DIRECTORY RELATIONAL_DB_URL \
    GRAPH_DATABASE_PROVIDER GRAPH_FILE_PATH VECTOR_DB_PROVIDER VECTOR_DB_URL \
    COGNEE_SESSION_STORE COGNEE_SESSION_DIR LLM_PROVIDER LLM_ENDPOINT LLM_MODEL LLM_API_KEY \
    EMBEDDING_PROVIDER EMBEDDING_ENDPOINT EMBEDDING_MODEL_NAME EMBEDDING_DIMENSIONS EMBEDDING_API_KEY \
    DEFAULT_USER_EMAIL COGNEE_RESPONSES_CLIENT_ENABLED COGNEE_MANAGED_ENDPOINT COGNEE_CODE_AUTOINDEX \
    COGNEE_HTTP_API_KEY_FILE COGNEE_HTTP_READY_FILE COGNEE_SESSION_PREFIX COGNEE_FLEET_API_KEY_FILE || true

# Apply LangSmith settings after all credential hydration.
# Trace emission is paused pending the LangSmith usage review.
export LANGSMITH_TRACING=false
export OTEL_TRACES_EXPORTER=none

if [[ -n "${LANGSMITH_API_KEY:-}" ]]; then
    export LANGSMITH_TRACING="${LANGSMITH_TRACING:-true}"
    export LANGSMITH_ENDPOINT=https://langsmith.ai.eng.redacted.invalid.com/api/v1
    export LANGSMITH_PROJECT=ApeXAI
    export OTEL_EXPORTER_OTLP_ENDPOINT=https://langsmith.ai.eng.redacted.invalid.com/api/v1/otel
    export OTEL_EXPORTER_OTLP_HEADERS="x-api-key=$LANGSMITH_API_KEY,Langsmith-Project=ApeXAI,Langsmith-Agent-Id=apexai,Langsmith-Agent-Environment=local"
fi

# Standalone LangSmith coding-agent hooks; native tracing above stays enabled.
unset APEXAI_LANGSMITH_ACTIVE APEXAI_LANGSMITH_BIN APEXAI_LANGSMITH_ROOT
export APEXAI_LANGSMITH_HOOK="$_apx_root/langsmith/hook.sh"
_apx_optional_hydrate langsmith _apx_langsmith_hydrate 10 \
    APEXAI_LANGSMITH_ACTIVE APEXAI_LANGSMITH_BIN APEXAI_LANGSMITH_HOOK APEXAI_LANGSMITH_ROOT || true
unset -f _apx_optional_hydrate

exec "$_apx_binary" "$@"
