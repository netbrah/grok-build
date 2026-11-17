#!/usr/bin/env bash
# Deprecated Spectre and ontap-spectre entry points use the ApexAI fleet launcher.
[[ $- == *x* ]] && set +x

apexai_launcher=/x/eng/apex/apexai/apexai.sh
if [[ ! -x "$apexai_launcher" ]]; then
    printf 'spectre: ApexAI launcher is unavailable at %s\n' "$apexai_launcher" >&2
    exit 127
fi
exec "$apexai_launcher" "$@"
