# shellcheck shell=bash
# Copy the checksummed standalone hook release into private host-local state.
# APEXAI_LANGSMITH_HOOKS=0 disables only these hooks, not native event tracing.

_apx_langsmith_private_dir() {
    local path=$1 owner mode
    [[ ! -L "$path" ]] || return 1
    if [[ ! -e "$path" ]]; then
        mkdir -m 700 -- "$path" 2>/dev/null || return 1
    fi
    [[ -d "$path" && ! -L "$path" ]] || return 1
    owner=$(stat -c %u -- "$path" 2>/dev/null) || return 1
    mode=$(stat -c %a -- "$path" 2>/dev/null) || return 1
    [[ "$owner" == "$UID" && "$mode" == 700 ]]
}

_apx_langsmith_copy() {
    local source=$1 target=$2 digest=$3 mode=$4 actual tmp
    [[ ! -L "$target" ]] || return 1
    if [[ -f "$target" ]]; then
        actual=$(sha256sum -- "$target" 2>/dev/null) || return 1
        [[ "${actual%% *}" == "$digest" ]] && return 0
    fi
    tmp="$target.$$.new"
    [[ ! -e "$tmp" && ! -L "$tmp" ]] || return 1
    cp -- "$source" "$tmp" 2>/dev/null || return 1
    actual=$(sha256sum -- "$tmp" 2>/dev/null) || { rm -f -- "$tmp"; return 1; }
    if [[ "${actual%% *}" != "$digest" ]]; then
        rm -f -- "$tmp"
        return 1
    fi
    chmod "$mode" -- "$tmp" && mv -fT -- "$tmp" "$target"
}

_apx_langsmith_hydrate() {
    unset APEXAI_LANGSMITH_ACTIVE APEXAI_LANGSMITH_BIN APEXAI_LANGSMITH_ROOT
    export APEXAI_LANGSMITH_HOOK="$_apx_root/langsmith/hook.sh"
    [[ "${APEXAI_LANGSMITH_HOOKS:-1}" != 0 && -n "${LANGSMITH_API_KEY:-}" \
       && "${LANGSMITH_TRACING:-true}" != false ]] || return 0
    local root=${APEXAI_LANGSMITH_EXTENSION_ROOT:-/x/eng/apex/fleet/extensions/langsmith-grok}
    local releases release version runtime cache digest artifact binary_digest= hook_digest= stamp now
    releases=$(readlink -f "$root/releases" 2>/dev/null) || return 0
    release=$(readlink -f "$root/current" 2>/dev/null) || return 0
    case "$release" in "$releases"/*) ;; *) return 0 ;; esac
    version=${release##*/}
    [[ "$version" =~ ^[a-zA-Z0-9._-]+$ && -r "$release/SHA256SUMS" \
       && -x "$release/bin/langsmith-grok" && -r "$release/hook.sh" ]] || return 0
    while read -r digest artifact; do
        [[ "$digest" =~ ^[[:xdigit:]]{64}$ ]] || continue
        case "$artifact" in
            bin/langsmith-grok) binary_digest=$digest ;;
            hook.sh) hook_digest=$digest ;;
        esac
    done < "$release/SHA256SUMS"
    [[ -n "$binary_digest" && -n "$hook_digest" ]] || return 0
    runtime=${APEXAI_LANGSMITH_LOCAL_ROOT:-/var/tmp/apex-langsmith-grok-${UID}}
    if ! _apx_langsmith_private_dir "$runtime" \
        || ! _apx_langsmith_private_dir "$runtime/releases" \
        || ! _apx_langsmith_private_dir "$runtime/releases/$version"; then
        printf 'apexai: private LangSmith hook state is unavailable; native tracing is unchanged\n' >&2
        return 0
    fi
    cache="$runtime/releases/$version"
    if ! _apx_langsmith_copy "$release/bin/langsmith-grok" "$cache/langsmith-grok" "$binary_digest" 500 \
        || ! _apx_langsmith_copy "$release/hook.sh" "$cache/hook.sh" "$hook_digest" 500; then
        printf 'apexai: LangSmith hook release verification failed; native tracing is unchanged\n' >&2
        return 0
    fi
    export APEXAI_LANGSMITH_ROOT=$runtime
    export APEXAI_LANGSMITH_BIN="$cache/langsmith-grok"
    export APEXAI_LANGSMITH_HOOK="$cache/hook.sh"
    export APEXAI_LANGSMITH_ACTIVE=1
    stamp="$runtime/recovery-started"
    now=$(date +%s)
    if [[ ! -e "$stamp" ]] || [[ $(stat -c %Y -- "$stamp" 2>/dev/null || printf 0) -lt $((now - 600)) ]]; then
        "$APEXAI_LANGSMITH_BIN" --launch-recovery </dev/null >/dev/null 2>&1 || true
        (umask 077; touch -- "$stamp") 2>/dev/null || true
    fi
    return 0
}
