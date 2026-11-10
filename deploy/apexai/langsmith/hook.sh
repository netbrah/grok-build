#!/usr/bin/env bash
# Managed telemetry only; stdout and exit status cannot change hook decisions.
if [[ "${APEXAI_LANGSMITH_ACTIVE:-0}" != 1 || ! -x "${APEXAI_LANGSMITH_BIN:-}" \
      || -z "${LANGSMITH_API_KEY:-}" || "${LANGSMITH_TRACING:-true}" == false ]]; then
    cat >/dev/null 2>&1
    exit 0
fi
"$APEXAI_LANGSMITH_BIN" "$@" >/dev/null 2>&1
exit 0
