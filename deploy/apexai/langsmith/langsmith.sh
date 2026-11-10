# shellcheck shell=bash
# Copy the checksummed standalone hook release into private host-local state.
# APEXAI_LANGSMITH_HOOKS=0 disables only these hooks, not native event tracing.

_apx_langsmith_private_dir() {
    local path=$1 create=${2:-1} metadata
    if [[ "$create" == 1 && ! -L "$path" && ! -e "$path" ]]; then
        (umask 077; mkdir -m 700 -- "$path") 2>/dev/null || :
    fi
    [[ ! -L "$path" && -d "$path" ]] || return 1
    metadata=$(stat -c '%u %a' -- "$path" 2>/dev/null) || return 1
    [[ "$metadata" == "$UID 700" ]]
}

_apx_langsmith_safe_parents() {
    local path=${1:-/} owner mode component current=/
    local -a components
    [[ "$path" == /* && "$path" != */../* && "$path" != */./* \
       && "$path" != */.. && "$path" != */. && "$path" != *[[:cntrl:]]* ]] || return 1
    IFS=/ read -r -a components <<< "${path#/}"
    for component in '' "${components[@]}"; do
        [[ -z "$component" ]] || current="${current%/}/$component"
        [[ ! -L "$current" && -d "$current" ]] || return 1
        read -r owner mode < <(stat -c '%u %a' -- "$current" 2>/dev/null) || return 1
        [[ "$owner" == 0 || "$owner" == "$UID" ]] || return 1
        if (( (8#$mode & 0022) != 0 )); then
            [[ "$owner" == 0 ]] && (( (8#$mode & 01000) != 0 )) || return 1
        fi
    done
}

_apx_langsmith_regular() {
    local path=$1 mode=$2 metadata
    [[ ! -L "$path" && -f "$path" && -r "$path" ]] || return 1
    metadata=$(stat -c '%u %a %h' -- "$path" 2>/dev/null) || return 1
    [[ "$metadata" == "$UID $mode 1" ]]
}

_apx_langsmith_verified() {
    local path=$1 digest=$2 before after actual
    _apx_langsmith_regular "$path" 500 && [[ -x "$path" ]] || return 1
    before=$(stat -c '%d:%i:%u:%a:%h:%s:%y:%z' -- "$path" 2>/dev/null) || return 1
    actual=$(sha256sum -- "$path" 2>/dev/null) || return 1
    after=$(stat -c '%d:%i:%u:%a:%h:%s:%y:%z' -- "$path" 2>/dev/null) || return 1
    [[ "${actual%% *}" == "$digest" && "$before" == "$after" ]] \
        && _apx_langsmith_regular "$path" 500
}

_apx_langsmith_replaceable() {
    local path=$1 owner
    [[ ! -L "$path" && ! -e "$path" ]] && return 0
    [[ ! -L "$path" && -f "$path" ]] || return 1
    owner=$(stat -c %u -- "$path" 2>/dev/null) || return 1
    [[ "$owner" == "$UID" ]]
}

_apx_langsmith_copy() (
    local source=$1 target=$2 digest=$3 tmp=
    _apx_langsmith_verified "$target" "$digest" && return 0
    _apx_langsmith_replaceable "$target" || return 1
    [[ ! -L "${source%/*}" && -d "${source%/*}" \
       && ! -L "$source" && -f "$source" && -r "$source" ]] || return 1
    tmp=$(umask 077; mktemp -- "${target%/*}/.apx-copy.XXXXXXXX") || return 1
    trap 'rm -f -- "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    chmod 600 -- "$tmp" && cp -- "$source" "$tmp" 2>/dev/null \
        && chmod 500 -- "$tmp" && _apx_langsmith_verified "$tmp" "$digest" \
        && _apx_langsmith_replaceable "$target" && mv -fT -- "$tmp" "$target"
)

_apx_langsmith_publish() (
    local target=$1 content=$2 kind=${3:-record} tmp=
    _apx_langsmith_replaceable "$target" || return 1
    tmp=$(umask 077; mktemp -- "${target%/*}/.apx-$kind.XXXXXXXX") || return 1
    trap 'rm -f -- "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    chmod 600 -- "$tmp" && printf '%s' "$content" > "$tmp" \
        && _apx_langsmith_regular "$tmp" 600 && _apx_langsmith_replaceable "$target" \
        && mv -fT -- "$tmp" "$target"
)

# Callers hold a local lock_fd until their subshell exits.
_apx_langsmith_open_lock() {
    local base=$1 path index identity
    for index in {0..15}; do
        path=$base
        [[ "$index" == 0 ]] || path="$base.private-$index"
        if [[ ! -L "$path" && ! -e "$path" ]]; then
            (umask 077; set -o noclobber; : > "$path") 2>/dev/null || :
        fi
        _apx_langsmith_regular "$path" 600 || continue
        identity=$(stat -c '%d:%i:%u:%a:%h' -- "$path" 2>/dev/null) || continue
        { exec {lock_fd}< "$path"; } 2>/dev/null || continue
        if _apx_langsmith_regular "$path" 600 \
            && [[ "$(stat -Lc '%d:%i:%u:%a:%h' -- "/proc/$BASHPID/fd/$lock_fd" 2>/dev/null)" == "$identity" ]]; then
            return 0
        fi
        exec {lock_fd}<&-
    done
    return 1
}

# Each reserved temporary namespace shares its publisher's lock.
_apx_langsmith_cleanup_temps() {
    local path kind=$2
    for path in "$1"/.apx-"$kind".????????; do
        [[ "${path##*.}" =~ ^[a-zA-Z0-9]{8}$ ]] || continue
        if _apx_langsmith_regular "$path" 600 || _apx_langsmith_regular "$path" 500; then
            rm -f -- "$path" || return 1
        fi
    done
}

_apx_langsmith_read_pin() {
    local path=$1 content schema cache version binary_digest hook_digest extra size
    _apx_langsmith_regular "$path" 600 || return 1
    size=$(stat -c %s -- "$path" 2>/dev/null) || return 1
    (( size <= 1024 )) || return 1
    content=$(cat -- "$path" 2>/dev/null) || return 1
    read -r schema cache version binary_digest hook_digest extra <<< "$content"
    [[ "$schema" == 1 && -z "$extra" && "$version" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]{0,119}$ \
       && "$cache" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]{0,139}$ \
       && ( "$cache" == "$version" || "$cache" == "$version".private-* ) \
       && "$binary_digest" =~ ^[a-f0-9]{64}$ && "$hook_digest" =~ ^[a-f0-9]{64}$ \
       && "$content" == "1 $cache $version $binary_digest $hook_digest" ]] || return 1
    printf '%s %s %s %s\n' "$cache" "$version" "$binary_digest" "$hook_digest"
}

_apx_langsmith_last_good() {
    local runtime=$1 index path record cache version binary_digest hook_digest
    for index in {0..15}; do
        path="$runtime/last-good"
        [[ "$index" == 0 ]] || path="$path.private-$index"
        record=$(_apx_langsmith_read_pin "$path") || continue
        read -r cache version binary_digest hook_digest <<< "$record"
        cache="$runtime/releases/$cache"
        _apx_langsmith_private_dir "$cache" 0 \
            && _apx_langsmith_verified "$cache/langsmith-grok" "$binary_digest" \
            && _apx_langsmith_verified "$cache/hook.sh" "$hook_digest" || continue
        printf '%s\n' "$cache"
        return 0
    done
    return 1
}

_apx_langsmith_prepare() (
    local runtime=$1 release=$2 version=$3 binary_digest=$4 hook_digest=$5
    local lock_fd index cache name record existing path pin_index scanned=0
    _apx_langsmith_open_lock "$runtime/.hydrate-lock" || return 1
    flock -w 3 "$lock_fd" || { _apx_langsmith_last_good "$runtime"; return $?; }
    _apx_langsmith_cleanup_temps "$runtime" record || return 1
    for path in "$runtime"/releases/*; do
        (( scanned += 1 ))
        (( scanned <= 256 )) || break
        _apx_langsmith_private_dir "$path" 0 || continue
        _apx_langsmith_cleanup_temps "$path" copy \
            && _apx_langsmith_cleanup_temps "$path" record || return 1
    done
    if [[ -n "$version" ]]; then
        for index in {0..15}; do
            name=$version
            [[ "$index" == 0 ]] || name="$version.private-$index"
            cache="$runtime/releases/$name"
            _apx_langsmith_private_dir "$cache" || continue
            record="$name $version $binary_digest $hook_digest"
            if [[ -L "$cache/.release" || -e "$cache/.release" ]]; then
                existing=$(_apx_langsmith_read_pin "$cache/.release") || continue
                [[ "$existing" == "$record" ]] || continue
            fi
            _apx_langsmith_replaceable "$cache/langsmith-grok" \
                && _apx_langsmith_replaceable "$cache/hook.sh" || continue
            _apx_langsmith_cleanup_temps "$cache" copy \
                && _apx_langsmith_cleanup_temps "$cache" record || return 1
            _apx_langsmith_copy "$release/bin/langsmith-grok" "$cache/langsmith-grok" "$binary_digest" \
                && _apx_langsmith_copy "$release/hook.sh" "$cache/hook.sh" "$hook_digest" || break
            _apx_langsmith_publish "$cache/.release" "1 $record"$'\n' || break
            for pin_index in {0..15}; do
                path="$runtime/last-good"
                [[ "$pin_index" == 0 ]] || path="$path.private-$pin_index"
                _apx_langsmith_replaceable "$path" || continue
                _apx_langsmith_publish "$path" "1 $record"$'\n' || :
                break
            done
            printf '%s\n' "$cache"
            return 0
        done
    fi
    _apx_langsmith_last_good "$runtime"
)

_apx_langsmith_recover() (
    local runtime=$1 binary=$2 lock_fd index stamp= now mtime
    _apx_langsmith_private_dir "$runtime" 0 || return 0
    _apx_langsmith_open_lock "$runtime/.recovery-lock" && flock -n "$lock_fd" || return 0
    _apx_langsmith_cleanup_temps "$runtime" recovery || return 0
    for index in {0..15}; do
        stamp="$runtime/recovery-started"
        [[ "$index" == 0 ]] || stamp="$stamp.private-$index"
        _apx_langsmith_replaceable "$stamp" && break
        stamp=
    done
    [[ -n "$stamp" ]] || return 0
    now=$(date +%s) || return 0
    if _apx_langsmith_regular "$stamp" 600; then
        mtime=$(stat -c %Y -- "$stamp" 2>/dev/null) || return 0
        if [[ "$mtime" =~ ^[0-9]{1,12}$ ]] && (( mtime <= now && mtime > now - 600 )); then
            return 0
        fi
    fi
    if timeout --kill-after=1s 2s "$binary" --launch-recovery {lock_fd}<&- </dev/null >/dev/null 2>&1; then
        _apx_langsmith_publish "$stamp" '' recovery || :
    fi
    return 0
)

_apx_langsmith_hydrate() {
    unset APEXAI_LANGSMITH_ACTIVE APEXAI_LANGSMITH_BIN APEXAI_LANGSMITH_ROOT
    export APEXAI_LANGSMITH_HOOK="$_apx_root/langsmith/hook.sh"
    [[ "${APEXAI_LANGSMITH_HOOKS:-1}" != 0 && -n "${LANGSMITH_API_KEY:-}" \
       && "${LANGSMITH_TRACING:-true}" != false ]] || return 0
    local root=${APEXAI_LANGSMITH_EXTENSION_ROOT:-/x/eng/apex/fleet/extensions/langsmith-grok}
    local runtime=${APEXAI_LANGSMITH_LOCAL_ROOT:-/var/tmp/apex-langsmith-grok-${UID}}
    local releases release= version= binary_digest= hook_digest= digest artifact extra available=0
    local fallback cache index candidate manifest_size
    releases=$(readlink -f "$root/releases" 2>/dev/null) || releases=
    release=$(readlink -f "$root/current" 2>/dev/null) || release=
    if [[ -n "$release" && "${release%/*}" == "$releases" \
          && "${release##*/}" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]{0,119}$ \
          && ! -L "$release/SHA256SUMS" && -f "$release/SHA256SUMS" && -r "$release/SHA256SUMS" ]]; then
        manifest_size=$(stat -c %s -- "$release/SHA256SUMS" 2>/dev/null) || manifest_size=0
        if (( manifest_size > 0 && manifest_size <= 65536 )); then
            while read -r digest artifact extra; do
                [[ "$digest" =~ ^[a-fA-F0-9]{64}$ && -z "$extra" ]] || continue
                case "$artifact" in
                    bin/langsmith-grok) binary_digest=${digest,,} ;;
                    hook.sh) hook_digest=${digest,,} ;;
                esac
            done < "$release/SHA256SUMS"
            if [[ -n "$binary_digest" && -n "$hook_digest" ]]; then
                version=${release##*/}
                available=1
            fi
        fi
    fi
    runtime=${runtime%/}
    fallback=$runtime
    [[ "$fallback" == /* ]] || fallback="/var/tmp/apex-langsmith-grok-${UID}"
    while ! _apx_langsmith_safe_parents "${fallback%/*}" || [[ ! -w "${fallback%/*}" ]]; do
        fallback=${fallback%/*}
        if [[ -z "$fallback" || "$fallback" == / ]]; then
            fallback="/var/tmp/apex-langsmith-grok-${UID}"
            break
        fi
    done
    for index in {0..15}; do
        candidate=$runtime
        [[ "$index" == 0 ]] || candidate="$fallback.private-$index"
        [[ "$candidate" == /* && "$candidate" != / && "$candidate" != *[[:cntrl:]]* ]] \
            && _apx_langsmith_safe_parents "${candidate%/*}" \
            && _apx_langsmith_private_dir "$candidate" "$available" \
            && _apx_langsmith_private_dir "$candidate/releases" "$available" || continue
        cache=$(_apx_langsmith_prepare "$candidate" "$release" "$version" "$binary_digest" "$hook_digest") || {
            available=0
            version=
            continue
        }
        export APEXAI_LANGSMITH_ROOT=$candidate
        export APEXAI_LANGSMITH_BIN="$cache/langsmith-grok"
        export APEXAI_LANGSMITH_HOOK="$cache/hook.sh"
        export APEXAI_LANGSMITH_ACTIVE=1
        _apx_langsmith_recover "$candidate" "$APEXAI_LANGSMITH_BIN" || :
        return 0
    done
    printf 'apexai: private LangSmith hook release is unavailable; native tracing is unchanged\n' >&2
    return 0
}
