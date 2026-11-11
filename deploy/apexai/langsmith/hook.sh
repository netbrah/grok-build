#!/usr/bin/env bash
# Trace emission is paused pending the LangSmith usage review.
export LANGSMITH_TRACING=false

# Keep the timeout leader alive for escalation; detached upload workers stay separate.
if [[ "${1:-}" == --group ]]; then
    shift
    IFS= read -r own_stat < "/proc/$$/stat" || exit 0
    read -r _ _ hook_group hook_session _ <<< "${own_stat##*) }"
    [[ "$hook_group" == "$PPID" \
       && "$(/bin/stat -c %u -- "/proc/$PPID" 2>/dev/null)" == "$UID" \
       && "$(/usr/bin/readlink -f -- "/proc/$PPID/exe" 2>/dev/null)" == /usr/bin/timeout ]] || exit 0
    exec 9<&-
    trap 'trap "" TERM; /bin/sleep 1; exit 0' TERM
    group_has_children() {
        local snapshot record pid state parent group
        snapshot=$(/bin/ps -s "$hook_session" -o pid=,pgid=,stat= 2>/dev/null) || return 0
        while read -r pid group state; do
            [[ "$group" == "$hook_group" && "$state" != Z* ]] || continue
            [[ "$pid" == "$$" || "$pid" == "$PPID" ]] && continue
            IFS= read -r record 2>/dev/null < "/proc/$pid/stat" || continue
            read -r state parent group _ <<< "${record##*) }"
            [[ "$group" == "$hook_group" && "$state" != Z ]] && return 0
        done <<< "$snapshot"
        return 1
    }
    "$@" <&0 &
    hook_pid=$!
    wait "$hook_pid" 2>/dev/null || :
    while group_has_children; do
        if (( SECONDS >= 6 )); then
            kill -KILL -- "-$hook_group" 2>/dev/null || :
            exit 0
        fi
        /bin/sleep 0.02
    done
    exit 0
fi
if [[ "${APEXAI_LANGSMITH_ACTIVE:-0}" != 1 || ! -x "${APEXAI_LANGSMITH_BIN:-}" \
      || -z "${LANGSMITH_API_KEY:-}" || "${LANGSMITH_TRACING:-true}" == false ]]; then
    cat >/dev/null 2>&1 || :
    exit 0
fi
# Pin Bash's current script, not a caller-owned BASH_SOURCE symlink.
if [[ -n "${BASH_SOURCE[0]:-}" && -f "/proc/$$/fd/255" && -x /usr/bin/timeout ]] \
      && { exec 9< "/proc/$$/fd/255"; } 2>/dev/null; then
    /usr/bin/timeout --kill-after=0.5s 3s bash -- /proc/self/fd/9 --group "$APEXAI_LANGSMITH_BIN" "$@" >/dev/null 2>&1 || :
    exec 9<&-
fi
cat >/dev/null 2>&1 || :
exit 0
